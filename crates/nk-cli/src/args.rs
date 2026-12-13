//! Reading the command line. Done by hand: the commands are few and the flags are plain.

use crate::adopt::AdoptArgs;
use crate::deliver::DeliverArgs;
use crate::doctor::DoctorArgs;
use crate::plan::PlanArgs;
use crate::prune::PruneArgs;
use crate::remote::RemoteCheckArgs;
use crate::room::RoomRunArgs;
use crate::sandbox::{SandboxFlags, parse_later_reviews, parse_pass_env_name, parse_review_rounds};
use crate::serve::ServeArgs;
use crate::effort::EffortArgs;
use crate::stats::StatsArgs;
use nk_core::Runtime;
use std::path::PathBuf;

mod remote;
mod room;
mod stats_deliver;

/// The places a flag can move. `None` (or an empty list) means "use the environment
/// variable or the default".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Dirs {
    pub runs: Option<PathBuf>,
    pub worktrees: Option<PathBuf>,
    pub personas: Option<PathBuf>,
    /// The folders skills are looked for in (`--skills-dir`, repeatable), in the order given.
    pub skills: Vec<PathBuf>,
    /// The model price file (`--prices`).
    pub prices: Option<PathBuf>,
}

/// Who a stuck run asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AskMode {
    Terminal,
    Nika,
    None,
}

/// The flags of `nk run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunArgs {
    pub mission: PathBuf,
    pub repo: Option<PathBuf>,
    pub allow_unchecked: bool,
    pub runtime: Option<Runtime>,
    /// `None` when the flag was not given: the default depends on whether stdin is a terminal.
    pub ask: Option<AskMode>,
    pub nika_channel: Option<String>,
    /// `--budget`, in cents. `None` when not given (then `NK_BUDGET` may still apply).
    pub budget_cents: Option<u64>,
    /// `--no-upload`: with `--nika-channel`, post the thread messages but do not send the
    /// run's events to the Nanika server.
    pub no_upload: bool,
    /// `--sandbox`, `--writable`, `--readable`, `--hide`, `--pass-env`, `--baseline`, `--reviews`.
    pub sandbox: SandboxFlags,
    pub quiet: bool,
    pub verbose: bool,
}

/// The flags of `nk resume`: the same ones `nk run` has for asking, spending and printing.
/// The mission and the repo come from the run's own log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResumeArgs {
    pub run: String,
    pub runtime: Option<Runtime>,
    pub ask: Option<AskMode>,
    pub nika_channel: Option<String>,
    pub budget_cents: Option<u64>,
    pub no_upload: bool,
    pub sandbox: SandboxFlags,
    pub quiet: bool,
    pub verbose: bool,
}

/// The flags of `nk eval run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EvalRunArgs {
    pub cases_dir: PathBuf,
    pub trials: Option<u32>,
    pub out: Option<PathBuf>,
    pub ask: Option<AskMode>,
    /// The budget of each trial's run, in cents.
    pub budget_cents: Option<u64>,
    pub sandbox: SandboxFlags,
    pub quiet: bool,
    /// Case names to run (`--only`, repeatable). Empty means every case.
    pub only: Vec<String>,
}

/// One subcommand with its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Check { mission: PathBuf },
    Run(RunArgs),
    Resume(ResumeArgs),
    Plan(PlanArgs),
    Adopt(AdoptArgs),
    Serve(ServeArgs),
    /// `nk serve drain [--config FILE] [--state PATH]`: asks the loop that serves the state to finish what is in motion and leave.
    ServeDrain { config: Option<PathBuf>, state: Option<PathBuf> },
    /// `nk answers [--config FILE]`: the answer records nk serve keeps, as JSON lines.
    Answers { config: Option<PathBuf> },
    Prune(PruneArgs),
    Stats(StatsArgs),
    /// `nk effort report [--since DAYS] [--json]`: what phases cost until they passed, by the effort they started with.
    EffortReport(EffortArgs),
    /// `nk room run [--name TEXT] [--wait-secs N] -- <command> [args...]`: waits for room on this Mac, then runs the command.
    RoomRun(RoomRunArgs),
    /// `nk room status [--json]`: the room's slots, its waiters and the Mac's signals.
    RoomStatus { json: bool },
    /// `nk room usage [--hours N] [--json]`: how busy the room's slots were, from its ledger.
    RoomUsage { hours: u64, json: bool },
    /// `nk remote status`: where the machine for checks on another machine stands.
    RemoteStatus,
    /// `nk remote stop`: stops the machine, now.
    RemoteStop,
    /// `nk remote check [--repo PATH] [--timeout-secs N] -- <command>`: sends one command to the machine, with no fallback.
    RemoteCheck(RemoteCheckArgs),
    Deliver(DeliverArgs),
    Doctor(DoctorArgs),
    Status { run: String, json: bool },
    Watch { run: String, json: bool, verbose: bool },
    Timeline { run: String, json: bool },
    /// `nk runs [--in-motion] [--json]`: `in_motion` lists only the runs that are going on now.
    Runs { json: bool, in_motion: bool },
    EvalRun(EvalRunArgs),
    EvalCompare { before: PathBuf, after: PathBuf },
}

/// What the command line asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    /// `--help` or no arguments.
    Help,
    Invocation { dirs: Dirs, command: Command },
}

/// The usage text, printed for `--help` and after a usage error.
pub(crate) const USAGE: &str = "\
nk: run missions with the Nanika engine

usage:
  nk check <mission.md>
  nk run <mission.md> [--repo PATH] [--allow-unchecked] [--runtime claude|codex]
         [--budget DOLLARS] [--ask terminal|nika|none] [--nika-channel '#name'] [--no-upload]
         [--sandbox on|off] [--writable FOLDER]... [--readable PATH]... [--hide PATH]...
         [--pass-env NAME]... [--baseline off|record|require|proof] [--reviews read-only|run]
         [--later-reviews fix|full] [--review-rounds 0-5]
         [--terse on|off] [--lean-code on|off] [--effort default|low|medium|high]
         [--review-effort default|low|medium|high] [--carry-chars N] [--resume-retry on|off]
         [--quiet] [--verbose]
  nk resume <run> [--runtime claude|codex] [--budget DOLLARS] [--ask terminal|nika|none]
         [--nika-channel '#name'] [--no-upload] [--sandbox on|off] [--writable FOLDER]...
         [--readable PATH]... [--hide PATH]... [--pass-env NAME]...
         [--baseline off|record|require|proof] [--reviews read-only|run]
         [--later-reviews fix|full] [--review-rounds 0-5]
         [--terse on|off] [--lean-code on|off] [--effort default|low|medium|high]
         [--review-effort default|low|medium|high] [--carry-chars N] [--resume-retry on|off]
         [--quiet] [--verbose]
  nk plan \"<goal>\" [--repo PATH] [--runtime claude|codex] [--out mission.md]
  nk adopt <mission.md> [--repo PATH] [--runtime claude|codex] [--out FILE] [--force]
  nk status <run> [--json]
  nk watch <run> [--json] [--verbose]
  nk timeline <run> [--json]
  nk runs [--json]
  nk runs --in-motion [--json]
  nk stats [trend [--by day|week] | oddities] [--window \"last 7 days\"] [--json]
  nk effort report [--since DAYS] [--json]
  nk room run [--name TEXT] [--wait-secs N] -- <command> [args...]
  nk room status [--json]
  nk room usage [--hours N] [--json]
  nk remote status
  nk remote stop
  nk remote check [--repo PATH] [--timeout-secs N] -- <command> [args...]
  nk deliver <run> (--patch [FILE] | --merge [--squash | --merge-commit] | --pr)
         [--into BRANCH] [--remote NAME] [--dry-run] [--even-if-not-accepted] [--again] [--json]
  nk doctor [--repo FOLDER] [--config FILE] [--workers] [--sandbox on|off] [--writable FOLDER]...
         [--readable PATH]... [--hide PATH]... [--pass-env NAME]... [--json]
  nk prune [--repo PATH] [--dry-run] [--force]
  nk serve [--config FILE] [--sandbox on|off] [--writable FOLDER]... [--readable PATH]...
         [--hide PATH]... [--pass-env NAME]... [--baseline off|record|require|proof]
         [--reviews read-only|run]
         [--later-reviews fix|full]
         [--terse on|off] [--lean-code on|off] [--effort default|low|medium|high]
         [--review-effort default|low|medium|high] [--carry-chars N] [--resume-retry on|off]
         [--runs-at-once N]
  nk serve check [--config FILE]
  nk serve drain [--config FILE] [--state PATH]
  nk answers [--config FILE]
  nk eval run <cases-dir> [--trials N] [--only CASE]... [--budget DOLLARS] [--out report.json]
         [--ask terminal|nika|none] [--sandbox on|off] [--writable FOLDER]... [--readable PATH]...
         [--hide PATH]... [--pass-env NAME]... [--baseline off|record|require|proof]
         [--reviews read-only|run]
         [--later-reviews fix|full] [--review-rounds 0-5]
         [--terse on|off] [--lean-code on|off] [--effort default|low|medium|high]
         [--review-effort default|low|medium|high] [--carry-chars N] [--resume-retry on|off]
         [--quiet]
  nk eval compare <before.json> <after.json>

<run> is a run id, a unique prefix of one, or a path to a run folder or its events.jsonl.
nk resume carries on a run whose process died; a run that is still alive is refused.
nk plan prints the mission it wrote (stdout) and its concerns (stderr); it never runs it.
nk adopt is for a mission written for the old orchestrator, which has no checks and so cannot run
here. A model reads it, in the repo, and proposes the CHECK lines each work phase's objective calls
for; it changes nothing else (the phase lines, the objectives and the free text stay as written).
The proposed checks must be read before the mission is run. The adopted mission goes to stdout, or
to --out, which never replaces a file that exists (the original included) unless --force is given.
The concerns, and one closing line (checks added to how many phases, phases that became reviews,
concerns), go to stderr. It never runs the mission.
nk stats prints figures about the runs folder: a summary (outcomes, share accepted, cost and
time at the middle and the 90th percentile, by repo, model, tier and persona); `trend` gives
runs, share accepted and cost by day or week; `oddities` lists runs and phases that look wrong,
each with one sentence of why. --window is `all` (the default), `last 7 days` or `last 20 runs`.
A folder with no runs prints one line and exits 0.
nk effort report reads the logs of finished runs and prints, in at most 40 lines, one row for each group of (repository, role,
the tier a phase started at, the effort of its first attempt): how many phases, how many passed on their first attempt, the
mean attempts, for work phases the mean blockers, and the mean tokens read, cost and time until the phase passed, every
attempt and climb counted. An attempt the engine gave back (it could not start) is not an attempt, and 1st try means the
checks passed on the first real attempt, before any review sent the phase back. A phase whose tokens or cost are unknown is
left out of that mean and counted; a group of fewer than ten phases says so; `passed` counts the phases that did. It reads only. --since DAYS keeps the runs that started in the last so
many days; --json prints every group.
nk room is one limit on heavy work for the whole Mac. nk room run waits for room (one slot by default; the Mac's
memory pressure must be normal and 40 GB of disk free), then runs the command with the terminal it was given and exits with
the command's own exit code (128 plus the signal when a signal ended it). Waiting, it says once a minute on stderr who has
the room and how many are ahead; it says nothing when room is free at once. Waiters go in the order they came. After
--wait-secs (default 3600, or `wait_secs` in room.json) the command runs anyway, and says so: a run is never lost to a slot.
The command runs with NK_ROOM_HELD=1, and an `nk room run` (or a check of a mission) that finds it set takes nothing, so
nothing waits on itself. Every heavy CHECK command of a mission waits for room the same way; a wait of more than 5 seconds is
written on its phase. A light check takes no room: it runs at once, takes no slot and writes no note. A check is light when every
program its command starts is in the list of light programs (grep egrep fgrep rg test [ [[ ls cat head tail wc diff cmp cut sort uniq
tr sed awk echo printf true false stat git jq cp mkdir basename dirname); the command is read by a small scanner, not a shell, and when
it cannot tell what a command starts (a path, a $ variable or an eval, sh, bash, env or xargs as the program, a here-document, a
background job, an unclosed quote, any backtick, a function definition, an assignment to PATH or GIT_*) the check is heavy; git is light
only for diff status log show ls-files grep rev-parse cat-file and without -c, -C, -x, --exec and the like, awk without system, getline
or |, rg without --pre, sort without --compress-program; a light check never goes to another machine. nk room status shows the slots, who holds each and for how long, the waiters in order, memory
pressure, swap in use and free disk, in at most 12 lines (--json has every field); it never waits and never takes a slot.
nk room usage [--hours N] [--json] reports from ledger.jsonl in the room's folder (one line for every hold that ended): the busy share of the slots, the waits and the top holders over the last N hours (24 by default, 1 to 2160).
Settings: room.json in the room's folder (~/.alluka/engine/room, or NK_ROOM_DIR): heavy_slots (1), wait_secs (3600),
min_free_disk_gb (40), light_programs (a list of program names that replaces the light list; an empty list means no check is light); an unknown key or a number out of range is refused with the key named, and then the defaults are not
used: nk room run exits 2 and a check fails its phase with those words. NK_ROOM=off makes every waiter run at once and take
nothing.
nk remote is for checks that run on another machine (a Colab runtime through the `colab` tool), which is off unless remote.json
exists (~/.alluka/engine/remote.json, or NK_REMOTE_CONFIG). nk remote status says whether it is on, the machine (up, not
running, or unknown), the compute balance, when the machine was last used, whether remote checks are paused after a fault, and
how the checks of each listed repository went (passed there, failed there and here, failed there and passed here, ran here after
a fault, failed there before the work and not run here) and each text that keeps a check here (never when it holds ...); it asks the tool for the machine and the balance every time it is run, so it takes a few seconds. nk remote stop stops the machine now (it waits up to two minutes for a check that is using it). nk remote check sends
one command to the machine for a listed repository: the checkout as it is on disk, with no fallback to this Mac and no
confirming run; it exits 0 when the command passed there, 1 when it failed or could not be run there. Every call into the machine
is about 4 seconds, and a check there costs more than its command by the looking up, the sending and the asking (measured: a
warm check whose command took 10.9 s there took 20.0 s in all, and the same command took 5.4 s here with the room free): the price
of not waiting for the room on this Mac. A plain fail on the machine (an exit from 1 to 123 or 125) in a check run before the work is the result and is not run again here (it is counted as failed there before the work); a time-out, a kill, 124, 126, 127 and 128 or more before the work pause nothing and are confirmed here like a fail after the work, whatever confirm_fail_here says; under --baseline require the check before the work is confirmed here like one after the work; after the work a fail is confirmed here as the repository's confirm_fail_here says. A check whose command names a path of the workspace that exists and is not sent (git ignores it, it is left out as a secret, it is a link that is not sent or leads to a path that is not sent, or git cannot judge it) is not sent: it runs here, with a note naming the path and the reason (nk reads words and does not run the shell: a path the shell builds, one relative to a cd, or one that differs only in case is not seen); nk remote check says the same on stderr and runs the command here with the command's own exit code. Ctrl-C asks the machine to end the command and stops. `nk serve` stops a machine
that has been unused for idle_stop_minutes (20 unless remote.json says), looking once a minute.
remote.json may say checks_at_once, 1 to 4 (1 unless it says): with 2 or more, up to that many checks are on the machine at the same moment, each in a slot of its own (a copy of the workspace and a build each, the first check in a slot pays a cold build); nk remote status then shows each slot (in use by which nk, or free, and the workspace last put there), nk remote check says its slot (passed on nk-checks (slot 2) in 10.9 s), a check that finds no slot free for 120 s runs here, and nk remote stop waits up to two minutes for the slots to come free. Keep 1 until a person has seen 2 work; an older nk refuses a remote.json that names checks_at_once.
nk deliver takes an accepted run's work the last step, and only because you asked: --patch
writes it as a patch file (a folder, or the current folder, gets a named file; an existing
file is never overwritten), --merge brings it into --into (default: the branch the run wrote
down when it started) as one squashed commit or, with --merge-commit, a merge commit, and --pr
pushes the branch under a readable name to --remote (default origin) and opens a pull request
with `gh`, printing its address alone on the last line. A merge or a pull request needs --into
when the run wrote down no target branch (an old log, or a run that started on a detached HEAD):
nk does not guess one, and --patch is still made. --dry-run says what would happen, command by
command, and exits 0 when it would go ahead and 1 when it would be refused. A run that did not
end accepted needs --even-if-not-accepted, and one that was delivered before needs --again.
Write --patch=FILE when the file could be mistaken for the run. When the run's events went to
the Nanika server, the delivery is recorded there too (`nika run delivered`); failing to record it
is a warning.
nk doctor says what a run on this computer would use and what is wrong with it: the programs
(claude, codex, nika, git, gh, bash), the folders, the budget, the sandbox for --repo (the
current folder unless given), whether Codex accepts your own Codex settings (only when codex is
found and the sandbox is on) and whether Nanika answers. Each row is ok, a warning or a problem,
with a sentence on what to do. Exit 0 with no problem (warnings are allowed), 1 otherwise. It
starts no agent, spends nothing and writes nothing but a temp file it removes, unless you give
--workers: then it also starts the real worker of each runtime that is installed and signed in
(claude, codex), once, on an empty scratch folder with a one-word task, under the same settings a
run would give it and within thirty seconds, and says \"starts\" or the first line of why not.
That spends a few tokens; a runtime that is not installed or not signed in gets a plain line
and is not an error. The codex model row says which model every Codex tier uses: the one in
NK_CODEX_MODEL, or when it is not set (or empty) none is named and Codex uses the model of its
own settings. One row says which
paths were added to the hidden list by --hide and NK_HIDE and why; with --config FILE (an nk
serve settings file) it also adds that file's own settings file, token file and state file, and
its \"hide\" list, to what it shows, each with where it came from.
The sandbox: writing workers are confined to their workspace, the temp folders and the folders
given with --writable (build caches are found and allowed). The credential stores they cannot
read are listed by `nk doctor`; --readable takes one off (for example ~/.config/gh for a mission
that uses `gh`). --hide PATH adds any path to that list, so no worker can read it (the one
exception: a path that is the worker's own workspace, or above it, is opened for that worker);
it may be repeated, NK_HIDE does the same (paths separated by `:`), and so does \"hide\" in the
nk serve settings file, and the three are put together. A relative --runs-dir, --worktrees-dir,
--hide, --readable or --writable is made whole against the folder nk was started in. `nk serve`
hides its own settings file, the token file it names and its state file from every worker
without being asked. --sandbox off removes the confinement and the first line of `nk run` then
says OFF. Variables: NK_SANDBOX (on|off), NK_WRITABLE_DIRS and NK_READABLE (folders separated by
`:`); a flag wins over its variable. The nk serve settings file takes \"sandbox\", \"writable\",
\"readable\", \"hide\" and \"pass_env\" too (under the flags, over the variables).
The environment: a worker, and each acceptance check, starts with this process's environment
minus the variables that carry a sign-in or reach an agent (tokens, keys, passwords, cloud and
Nanika credentials; `nk doctor` lists the names it drops now). --pass-env NAME lets one through by
its exact name and may be repeated; NK_PASS_ENV does the same (names separated by `:`). Letting a
name through is never a replacement: the flags' names, the settings file's \"pass_env\" list and
NK_PASS_ENV's names are put together. A check still runs as you, outside the wall that confines
a worker's tools. With the sandbox on it cannot READ the paths a worker cannot (a denylist of
sign-in files: one that is on no list is readable), but it can still write wherever you can and use
the network; its environment is filtered too.
The baseline: before a work phase's first attempt its checks are run once, to see which already
pass. --baseline record (the default) writes the results to the log, tells the worker where each
check stands and warns when a phase is accepted although every check already passed; require
fails a phase whose checks all passed before any work (no worker is started); proof is record
but stops at the first check that fails before the work; off skips the
run. Variable: NK_BASELINE (a flag wins over it); the nk serve settings file takes \"baseline\".
Reviews: with --reviews run (the default while the sandbox is on) a reviewer may run the
project's tests and other commands, confined like a writer. Whatever it leaves behind is thrown
away, and if it leaves a tracked file changed its verdict is not used (it is asked again).
--reviews read-only keeps a reviewer to reading; it is the only choice with --sandbox off, and
asking for run then is refused. Variable: NK_REVIEWS (a flag wins over it); the nk serve
settings file takes \"reviews\". The line `nk run` prints about the sandbox says which it is.
Later reviews: with --later-reviews fix (the default) the first review of a phase is as hard as it always was, and a
review after a send-back judges the fix: it is told what was sent back and what the fix changed, answers for each
blocker, and what else it finds is written down as an open finding that blocks nothing. A run that ends accepted with
open findings says so (`accepted with 3 open findings (2 in this run's work, 1 in code it did not change)`), and when
some are in its work it writes followup.md in its folder, a mission for them that nk never runs by itself.
--later-reviews full is the old loop, every review the same as the first, no open findings, no follow-up. Variable:
NK_LATER_REVIEWS (a flag wins over it, then the variable, then the nk serve settings file's \"later_reviews\", then fix).
Review rounds: --review-rounds N (0 to 5, 2 by default) is how many times a review may send work back; with 0 the first
review that has blockers ends the run at once, with no rework and no second review. Variable: NK_REVIEW_ROUNDS (a flag wins).
The cost switches (all off, or at the number they always were, unless asked; a run then is exactly as it was before
they existed): --terse on adds one rule to every worker's standing rules, short plain prose for a person (code,
commands, paths and test output are never shortened); --lean-code on adds one to a work phase's: the least code that
passes; --effort low|medium|high starts a Claude WRITER (a work phase or a fix round) with that reasoning effort (default
leaves it to the program; nothing above high is accepted; a Codex worker ignores it and the log says so once for each role that sets one);
--review-effort sets the same for a Claude REVIEWER, and --effort alone leaves every reviewer at the program's default;
--carry-chars N (200 to 20000, 1500
by default) is how much of an earlier phase's final message a later phase reads; --resume-retry on makes a retry of a
work phase by the same runtime on the same model go on in the session of the attempt before it, told only the failure
(a retry on another model, or after an attempt that left nothing, starts fresh as before). Variables: NK_TERSE,
NK_LEAN_CODE, NK_EFFORT, NK_REVIEW_EFFORT, NK_CARRY_CHARS, NK_RESUME_RETRY. Order: a flag, else its variable, else (nk serve)
the settings file's \"terse\", \"lean_code\", \"effort\", \"review_effort\", \"carry_chars\", \"resume_retry\", else the default. `nk eval run` records them
in its report, and `nk eval compare` names every setting that differs between two reports and prints each case's
pass rate, cost, time and tokens side by side.
nk prune deletes the nk/<run> branches in a repo (the current folder unless --repo) that are
merged into the default branch or whose commits are kept elsewhere; one that is checked out in
a worktree, or holds commits found nowhere else, is kept and the reason printed. --force also
deletes the unmerged ones. A branch whose run folder holds a followup.md (the mission a run with open findings leaves, which
starts from that branch) is kept as well, even when merged; --force deletes it too. --dry-run changes nothing.
nk answers prints, one JSON object a line and oldest first, a record of every question nk serve asked:
the question, its task and run, its kind (plan, delivery, hold, rest), when it was asked, the answer, who
gave it and when, and what came of it (merged, pull request, patch, left, expired, failed, a plan's run and
how it ended, and so on). It reads the state file nk serve uses (found through the same settings file,
--config), and may be run while nk serve runs.
nk serve runs nk as a Nanika agent in the foreground (Ctrl-C stops it). Its settings are a JSON
file: --config, else NK_SERVE_CONFIG, else ~/.alluka/engine/serve.json. The program it calls is
\"nika_program\" in that file (the old \"crew_program\" is still read when \"nika_program\" is
absent), else NK_NIKA_BIN, else `nika`. nk serve check reads the settings, says what is wrong
(and which of the two keys it read), and proves `nika members` works as the agent; it starts
nothing.
With --nika-channel, a run's thread messages go to Nanika and so does its whole event trace
(`nika run create` and `nika run append`) and its change, as one patch (`nika run patch`), so
teammates see the timeline and the diff. --no-upload keeps the messages and skips both; a `nika`
program too old to have `run` commands does the same, with one warning.
--budget (or NK_BUDGET) is the most a run may spend, in dollars (5, 0.50). Before each attempt
the engine checks it: with a person to ask, it asks whether to keep going; with nobody to ask,
the phase fails as over budget. Only attempts whose cost is known count. In nk eval run it
applies to each trial's run.
nk eval run takes the folders of <cases-dir> that hold a case.json and skips the rest;
--only runs just the cases with that name (the name in case.json), and may be repeated.

places (flag, then environment variable, then default):
  --runs-dir       NK_RUNS_DIR        ~/.alluka/engine/runs
  --worktrees-dir  NK_WORKTREES_DIR   ~/.alluka/engine/worktrees
  --personas-dir   NK_PERSONAS_DIR    ~/nanika/personas
  --skills-dir     NK_SKILLS_DIRS     ~/.claude/skills then ~/nanika/.claude/skills
                   (--skills-dir may be repeated; NK_SKILLS_DIRS is colon separated;
                    the first folder that has a skill wins)
  --prices         NK_PRICES          ~/.alluka/engine/prices.json (only if it exists)
programs: NK_CLAUDE_BIN, NK_CODEX_BIN, NK_NIKA_BIN (the old NK_CREW_BIN is read when it is not set), NK_GIT_BIN, NK_GH_BIN
codex model: NK_CODEX_MODEL names the model of every Codex tier (quick, work, think, apex) in runs, the
  planner, triage, the answerer and nk doctor; unset or empty, nk names none and Codex uses the model
  of its own settings. nk doctor's codex model row says which.

exit codes: 0 accepted, 1 failed, 130 cancelled, 2 usage or invalid mission
nk serve drain asks the loop that serves a state file (--state, else the one in the settings file) to finish what is in
motion, start nothing new (no run, no plan, no run carried on; an approved plan stays approved) and exit with 0 after it
prints `drained` on stderr. It writes <state file>.drain, which the loop sees at its next turn, and returns at once, saying
what the loop waits for (`asked to drain: 1 run in motion`). A run at rest waiting for a person does not hold it: it is
carried on at the next start. With no loop serving that state it exits with 3. nk runs --in-motion lists the runs going on
now on this Mac, whichever nk started them: a start with no end whose events.lock a live process holds (run, title,
repository, how long, process); it only reads.
nk serve exits with 3 when another loop is already serving the same world: one loop holds a lock
beside the state file (<state file>.lock) for as long as it lives, a second one says which process
holds it and touches nothing, and a loop that finds at a poll that another one holds the lock
stops at once. nk serve check says whether a loop holds the lock. Neither the lock file
(<state file>.lock) nor a run's events.lock is to be removed while its holder runs: with the file
removed, a second loop can start until the first one's next poll, and a second program can open
a run's log. A run in progress is still safe from a second loop, which cannot open its log.";

/// The largest budget accepted, in cents ($10 billion): anything bigger is a typo.
const MAX_BUDGET_CENTS: f64 = 1_000_000_000_000.0;

/// Reads an amount of dollars (`5`, `0.50`, `$12.5`) as whole cents. It must be a positive,
/// finite number worth at least one cent. `Err` says what was wrong, without naming the
/// flag or variable it came from, so the caller can add that.
pub(crate) fn parse_budget(text: &str) -> Result<u64, String> {
    let wrong = || format!("not a positive amount of dollars (like 5 or 0.50): `{text}`");
    let trimmed = text.trim();
    let amount = trimmed.strip_prefix('$').unwrap_or(trimmed);
    let dollars: f64 = amount.parse().map_err(|_| wrong())?;
    if !dollars.is_finite() || dollars <= 0.0 {
        return Err(wrong());
    }
    let cents = (dollars * 100.0).round();
    if cents < 1.0 {
        return Err(format!("less than one cent: `{text}`"));
    }
    if cents > MAX_BUDGET_CENTS {
        return Err(format!("too large to be a budget: `{text}`"));
    }
    Ok(cents as u64)
}

/// Parses everything after the program name. `Err` is a one-line usage message.
pub(crate) fn parse_args(args: &[String]) -> Result<Parsed, String> {
    let mut parser = Parser { tokens: args.to_vec(), pos: 0, dirs: Dirs::default(), help: false };
    let name = loop {
        match parser.next_token() {
            None => return Ok(Parsed::Help),
            Some(Token::Word(word)) => break word,
            Some(Token::Flag(flag, inline)) => {
                if !parser.global(&flag, inline)? {
                    return Err(format!("unknown flag {flag}"));
                }
            }
        }
    };
    let command = match name.as_str() {
        "help" => return Ok(Parsed::Help),
        "check" => {
            let mut words = parser.words_only("check")?;
            Command::Check { mission: PathBuf::from(one_word(&mut words, "check", "a mission file")?) }
        }
        "run" => parser.run()?,
        "resume" => parser.resume()?,
        "plan" => parser.plan()?,
        "adopt" => parser.adopt()?,
        "serve" => parser.serve()?,
        "answers" => parser.answers()?,
        "prune" => parser.prune()?,
        "stats" => parser.stats()?,
        "effort" => parser.effort()?,
        "room" => parser.room()?,
        "remote" => parser.remote()?,
        "deliver" => parser.deliver()?,
        "doctor" => {
            let command = parser.doctor()?;
            // The review words are not a doctor setting, like `--baseline` and `--reviews` (which its own parser refuses).
            if matches!(&command, Command::Doctor(doctor) if doctor.sandbox.later_reviews.is_some()) {
                return Err("nk doctor: unknown flag --later-reviews".to_string());
            }
            if matches!(&command, Command::Doctor(doctor) if doctor.sandbox.review_rounds.is_some()) {
                return Err("nk doctor: unknown flag --review-rounds".to_string());
            }
            command
        }
        "status" => {
            let (words, json, _) = parser.words_and_json("status")?;
            Command::Status { run: one_word_of(words, "status", "a run")?, json }
        }
        "watch" => {
            let (words, json, verbose) = parser.words_and_json("watch")?;
            Command::Watch { run: one_word_of(words, "watch", "a run")?, json, verbose }
        }
        "timeline" => {
            let (words, json, _) = parser.words_and_json("timeline")?;
            Command::Timeline { run: one_word_of(words, "timeline", "a run")?, json }
        }
        "runs" => {
            // For `runs` the third flag is `--in-motion`.
            let (words, json, in_motion) = parser.words_and_json("runs")?;
            if !words.is_empty() {
                return Err("nk runs takes no arguments".to_string());
            }
            Command::Runs { json, in_motion }
        }
        "eval" => parser.eval()?,
        other => return Err(format!("unknown command `{other}`")),
    };
    if parser.help {
        return Ok(Parsed::Help);
    }
    Ok(Parsed::Invocation { dirs: parser.dirs, command })
}

/// A word or a flag, as the command line gave it.
enum Token {
    Word(String),
    /// The flag name (with its dashes) and the value after `=`, when written that way.
    Flag(String, Option<String>),
}

struct Parser {
    tokens: Vec<String>,
    pos: usize,
    dirs: Dirs,
    help: bool,
}

impl Parser {
    fn next_token(&mut self) -> Option<Token> {
        let raw = self.tokens.get(self.pos)?.clone();
        self.pos += 1;
        if raw == "-h" || raw == "--help" {
            self.help = true;
            return self.next_token();
        }
        if raw == "-q" {
            return Some(Token::Flag("--quiet".to_string(), None));
        }
        if raw == "-v" {
            return Some(Token::Flag("--verbose".to_string(), None));
        }
        if raw.starts_with("--") && raw.len() > 2 {
            return Some(match raw.split_once('=') {
                Some((flag, value)) => Token::Flag(flag.to_string(), Some(value.to_string())),
                None => Token::Flag(raw, None),
            });
        }
        Some(Token::Word(raw))
    }

    /// The value of a flag: the part after `=`, or else the next argument.
    fn value(&mut self, flag: &str, inline: Option<String>) -> Result<String, String> {
        if let Some(value) = inline {
            return Ok(value);
        }
        match self.tokens.get(self.pos) {
            Some(next) => {
                self.pos += 1;
                Ok(next.clone())
            }
            None => Err(format!("{flag} needs a value")),
        }
    }

    /// The value of `--budget`, in cents.
    fn budget(&mut self, flag: &str, inline: Option<String>) -> Result<u64, String> {
        let text = self.value(flag, inline)?;
        parse_budget(&text).map_err(|why| format!("--budget: {why}"))
    }

    /// Handles the flags every command shares. `Ok(false)` means it is not one of them.
    fn global(&mut self, flag: &str, inline: Option<String>) -> Result<bool, String> {
        if !matches!(flag, "--runs-dir" | "--worktrees-dir" | "--personas-dir" | "--skills-dir" | "--prices") {
            return Ok(false);
        }
        let value = PathBuf::from(self.value(flag, inline)?);
        match flag {
            "--runs-dir" => self.dirs.runs = Some(value),
            "--worktrees-dir" => self.dirs.worktrees = Some(value),
            "--personas-dir" => self.dirs.personas = Some(value),
            "--skills-dir" => self.dirs.skills.push(value),
            _ => self.dirs.prices = Some(value),
        }
        Ok(true)
    }

    /// Handles a flag that is not the command's own: first the sandbox, `--pass-env`, `--hide`,
    /// baseline and reviews flags (for the commands that have them, into `sandbox`), then the
    /// shared places. `Ok(false)` means unknown.
    fn other(&mut self, sandbox: Option<&mut SandboxFlags>, flag: &str, inline: Option<String>) -> Result<bool, String> {
        if let Some(sandbox) = sandbox {
            if flag == "--pass-env" {
                let text = self.value(flag, inline)?;
                let name = parse_pass_env_name(&text).map_err(|why| format!("--pass-env {why}"))?;
                if !sandbox.pass_env.contains(&name) {
                    sandbox.pass_env.push(name);
                }
                return Ok(true);
            }
            // How a review after a send-back is run. It is read here, beside the other guard flags, because the file
            // that reads those belongs to another lane this wave; `nk doctor` refuses it after the parse (see `parse_args`).
            if flag == "--later-reviews" {
                let text = self.value(flag, inline)?;
                sandbox.later_reviews = Some(parse_later_reviews(&text).map_err(|why| format!("--later-reviews {why}"))?);
                return Ok(true);
            }
            if flag == "--review-rounds" {
                let text = self.value(flag, inline)?;
                sandbox.review_rounds = Some(parse_review_rounds(&text).map_err(|why| format!("--review-rounds {why}"))?);
                return Ok(true);
            }
            if self.sandbox_flag(sandbox, flag, &inline)? {
                return Ok(true);
            }
        }
        self.global(flag, inline)
    }

    fn words_only(&mut self, command: &str) -> Result<Vec<String>, String> {
        let mut words = Vec::new();
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, inline) => {
                    if !self.global(&flag, inline)? {
                        return Err(format!("nk {command}: unknown flag {flag}"));
                    }
                }
            }
        }
        Ok(words)
    }

    /// Words, `--json`, and (for `watch` only) `--verbose`.
    fn words_and_json(&mut self, command: &str) -> Result<(Vec<String>, bool, bool), String> {
        let (mut words, mut json, mut verbose) = (Vec::new(), false, false);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, _) if flag == "--json" => json = true,
                Token::Flag(flag, _) if flag == "--verbose" && command == "watch" => verbose = true,
                Token::Flag(flag, _) if flag == "--in-motion" && command == "runs" => verbose = true,
                Token::Flag(flag, inline) => {
                    if !self.global(&flag, inline)? {
                        return Err(format!("nk {command}: unknown flag {flag}"));
                    }
                }
            }
        }
        Ok((words, json, verbose))
    }

    fn run(&mut self) -> Result<Command, String> {
        let mut words = Vec::new();
        let mut args = RunArgs {
            mission: PathBuf::new(),
            repo: None,
            allow_unchecked: false,
            runtime: None,
            ask: None,
            nika_channel: None,
            budget_cents: None,
            no_upload: false,
            sandbox: SandboxFlags::default(),
            quiet: false,
            verbose: false,
        };
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--repo" => args.repo = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--allow-unchecked" => args.allow_unchecked = true,
                    "--runtime" => args.runtime = Some(parse_runtime(&self.value(&flag, inline)?)?),
                    "--ask" => args.ask = Some(parse_ask(&self.value(&flag, inline)?)?),
                    "--nika-channel" | "--crew-channel" => args.nika_channel = Some(self.value(&flag, inline)?),
                    "--budget" => args.budget_cents = Some(self.budget(&flag, inline)?),
                    "--no-upload" => args.no_upload = true,
                    "--quiet" => args.quiet = true,
                    "--verbose" => args.verbose = true,
                    _ => {
                        if !self.other(Some(&mut args.sandbox), &flag, inline)? {
                            return Err(format!("nk run: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        args.mission = PathBuf::from(one_word(&mut words, "run", "a mission file")?);
        Ok(Command::Run(args))
    }

    fn resume(&mut self) -> Result<Command, String> {
        let mut words = Vec::new();
        let mut args = ResumeArgs {
            run: String::new(),
            runtime: None,
            ask: None,
            nika_channel: None,
            budget_cents: None,
            no_upload: false,
            sandbox: SandboxFlags::default(),
            quiet: false,
            verbose: false,
        };
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--runtime" => args.runtime = Some(parse_runtime(&self.value(&flag, inline)?)?),
                    "--ask" => args.ask = Some(parse_ask(&self.value(&flag, inline)?)?),
                    "--nika-channel" | "--crew-channel" => args.nika_channel = Some(self.value(&flag, inline)?),
                    "--budget" => args.budget_cents = Some(self.budget(&flag, inline)?),
                    "--no-upload" => args.no_upload = true,
                    "--quiet" => args.quiet = true,
                    "--verbose" => args.verbose = true,
                    _ => {
                        if !self.other(Some(&mut args.sandbox), &flag, inline)? {
                            return Err(format!("nk resume: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        args.run = one_word(&mut words, "resume", "a run")?;
        Ok(Command::Resume(args))
    }

    /// `nk plan "<goal>" [--repo PATH] [--runtime ..] [--out FILE]`. The goal is every word
    /// that is not a flag, joined by spaces, so quoting it is a habit and not a requirement.
    fn plan(&mut self) -> Result<Command, String> {
        let (mut words, mut repo, mut runtime, mut out) = (Vec::new(), None, None, None);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--repo" => repo = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--runtime" => runtime = Some(parse_runtime(&self.value(&flag, inline)?)?),
                    "--out" => out = Some(PathBuf::from(self.value(&flag, inline)?)),
                    _ => {
                        if !self.global(&flag, inline)? {
                            return Err(format!("nk plan: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        if words.is_empty() {
            return Err("nk plan needs a goal, in quotes".to_string());
        }
        Ok(Command::Plan(PlanArgs { goal: words.join(" "), repo, runtime, out }))
    }

    /// `nk adopt <mission.md> [--repo PATH] [--runtime ..] [--out FILE] [--force]`.
    fn adopt(&mut self) -> Result<Command, String> {
        let (mut words, mut repo, mut runtime, mut out, mut force) = (Vec::new(), None, None, None, false);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--repo" => repo = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--runtime" => runtime = Some(parse_runtime(&self.value(&flag, inline)?)?),
                    "--out" => out = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--force" => force = true,
                    _ => {
                        if !self.global(&flag, inline)? {
                            return Err(format!("nk adopt: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        let mission = PathBuf::from(one_word(&mut words, "adopt", "a mission file")?);
        Ok(Command::Adopt(AdoptArgs { mission, repo, runtime, out, force }))
    }

    /// `nk serve [--config FILE] [--runs-at-once N] [sandbox flags]` and `nk serve check [--config FILE]`.
    fn serve(&mut self) -> Result<Command, String> {
        let (mut words, mut config, mut sandbox, mut state, mut runs_at_once) = (Vec::new(), None, SandboxFlags::default(), None, None);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--config" => config = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--state" => state = Some(PathBuf::from(self.value(&flag, inline)?)),
                    // Kept as the words it was given: whoever resolves it refuses a value that is not a number from 1 to 4, by name.
                    "--runs-at-once" => runs_at_once = Some(self.value(&flag, inline)?),
                    _ => {
                        if !self.other(Some(&mut sandbox), &flag, inline)? {
                            return Err(format!("nk serve: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        if matches!(words.as_slice(), [word] if word == "drain") {
            return Ok(Command::ServeDrain { config, state });
        }
        if state.is_some() {
            return Err("nk serve: --state belongs to `nk serve drain`".to_string());
        }
        let check = match words.as_slice() {
            [] => false,
            [word] if word == "check" => true,
            _ => return Err("nk serve takes no arguments, or `check` or `drain`".to_string()),
        };
        Ok(Command::Serve(ServeArgs { config, check, sandbox, runs_at_once }))
    }

    /// `nk answers [--config FILE]`.
    fn answers(&mut self) -> Result<Command, String> {
        let mut config = None;
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => return Err(format!("nk answers takes no arguments, only --config; got `{word}`")),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--config" => config = Some(PathBuf::from(self.value(&flag, inline)?)),
                    _ => return Err(format!("nk answers: unknown flag {flag}")),
                },
            }
        }
        Ok(Command::Answers { config })
    }

    /// `nk prune [--repo PATH] [--dry-run] [--force]`.
    fn prune(&mut self) -> Result<Command, String> {
        let (mut repo, mut dry_run, mut force) = (None, false, false);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => return Err(format!("nk prune takes no arguments, only flags; got `{word}`")),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--repo" => repo = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--dry-run" => dry_run = true,
                    "--force" => force = true,
                    _ => {
                        if !self.global(&flag, inline)? {
                            return Err(format!("nk prune: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        Ok(Command::Prune(PruneArgs { repo, dry_run, force }))
    }

    fn eval(&mut self) -> Result<Command, String> {
        let sub = match self.next_token() {
            Some(Token::Word(word)) => word,
            _ => return Err("nk eval needs `run` or `compare`".to_string()),
        };
        let mut words = Vec::new();
        let (mut trials, mut out, mut ask, mut budget_cents, mut quiet, mut only) = (None, None, None, None, false, Vec::new());
        let mut sandbox = SandboxFlags::default();
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, inline) => match (sub.as_str(), flag.as_str()) {
                    ("run", "--trials") => {
                        let text = self.value(&flag, inline)?;
                        let n: u32 = text.parse().map_err(|_| format!("--trials must be a whole number, not `{text}`"))?;
                        if n == 0 {
                            return Err("--trials must be at least 1".to_string());
                        }
                        trials = Some(n);
                    }
                    ("run", "--only") => {
                        let name = self.value(&flag, inline)?;
                        if name.trim().is_empty() {
                            return Err("--only needs a case name".to_string());
                        }
                        only.push(name);
                    }
                    ("run", "--budget") => budget_cents = Some(self.budget(&flag, inline)?),
                    ("run", "--out") => out = Some(PathBuf::from(self.value(&flag, inline)?)),
                    ("run", "--ask") => ask = Some(parse_ask(&self.value(&flag, inline)?)?),
                    ("run", "--quiet") => quiet = true,
                    _ => {
                        let own = (sub == "run").then_some(&mut sandbox);
                        if !self.other(own, &flag, inline)? {
                            return Err(format!("nk eval {sub}: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        match sub.as_str() {
            "run" => {
                let dir = one_word(&mut words, "eval run", "a cases folder")?;
                Ok(Command::EvalRun(EvalRunArgs { cases_dir: PathBuf::from(dir), trials, out, ask, budget_cents, sandbox, quiet, only }))
            }
            "compare" => {
                if words.len() != 2 {
                    return Err("nk eval compare needs two report files".to_string());
                }
                let after = PathBuf::from(words.remove(1));
                Ok(Command::EvalCompare { before: PathBuf::from(words.remove(0)), after })
            }
            other => Err(format!("unknown eval command `{other}`")),
        }
    }
}

fn parse_runtime(text: &str) -> Result<Runtime, String> {
    match text {
        "claude" => Ok(Runtime::Claude),
        "codex" => Ok(Runtime::Codex),
        other => Err(format!("--runtime must be claude or codex, not `{other}`")),
    }
}

fn parse_ask(text: &str) -> Result<AskMode, String> {
    match text {
        "terminal" => Ok(AskMode::Terminal),
        // `crew` is the old word for the app, still accepted and no longer advertised.
        "nika" | "crew" => Ok(AskMode::Nika),
        "none" => Ok(AskMode::None),
        other => Err(format!("--ask must be terminal, nika or none, not `{other}`")),
    }
}

fn one_word(words: &mut Vec<String>, command: &str, what: &str) -> Result<String, String> {
    match words.len() {
        0 => Err(format!("nk {command} needs {what}")),
        1 => Ok(words.remove(0)),
        _ => Err(format!("nk {command} takes one argument, {what}; got {}", words.len())),
    }
}

fn one_word_of(mut words: Vec<String>, command: &str, what: &str) -> Result<String, String> {
    one_word(&mut words, command, what)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Parsed, String> {
        let args: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        parse_args(&args)
    }

    fn command(line: &str) -> Command {
        match parse(line) {
            Ok(Parsed::Invocation { command, .. }) => command,
            other => panic!("expected a command from `{line}`, got {other:?}"),
        }
    }

    fn dirs(line: &str) -> Dirs {
        match parse(line) {
            Ok(Parsed::Invocation { dirs, .. }) => dirs,
            other => panic!("expected a command from `{line}`, got {other:?}"),
        }
    }

    #[test]
    fn no_arguments_and_help_flags_ask_for_help() {
        assert_eq!(parse(""), Ok(Parsed::Help));
        assert_eq!(parse("--help"), Ok(Parsed::Help));
        assert_eq!(parse("run -h m.md"), Ok(Parsed::Help));
        assert_eq!(parse("help"), Ok(Parsed::Help));
    }

    #[test]
    fn check_takes_exactly_one_file() {
        assert_eq!(command("check m.md"), Command::Check { mission: "m.md".into() });
        assert!(parse("check").is_err());
        assert!(parse("check a.md b.md").is_err());
    }

    #[test]
    fn ask_nika_and_nika_channel_are_the_names_and_the_old_crew_ones_are_still_accepted() {
        for (flags, ask, channel) in [
            ("--ask nika --nika-channel #runs", AskMode::Nika, "#runs"),
            ("--ask crew --crew-channel #runs", AskMode::Nika, "#runs"),
            ("--ask=nika --crew-channel=#runs", AskMode::Nika, "#runs"),
            ("--ask=crew --nika-channel=#runs", AskMode::Nika, "#runs"),
        ] {
            let Command::Run(args) = command(&format!("run m.md {flags}")) else { panic!("not run") };
            assert_eq!((args.ask, args.nika_channel.as_deref()), (Some(ask), Some(channel)), "{flags}");
            let Command::Resume(args) = command(&format!("resume run_1 {flags}")) else { panic!("not resume") };
            assert_eq!((args.ask, args.nika_channel.as_deref()), (Some(ask), Some(channel)), "{flags}");
        }
        assert!(parse("run m.md --ask maybe").unwrap_err().contains("terminal, nika or none"));
    }

    #[test]
    fn the_help_names_the_new_flag_and_word_and_not_the_old_ones() {
        let flat = USAGE.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("--ask terminal|nika|none") && flat.contains("--nika-channel '#name'"), "{flat}");
        assert!(!flat.contains("--crew-channel") && !flat.contains("terminal|crew|none"), "the old names are accepted but not advertised");
    }

    #[test]
    fn run_reads_every_flag_with_a_space_or_an_equals_sign() {
        let cmd = command("run m.md --repo /r --allow-unchecked --runtime codex --ask=nika --crew-channel=#runs --budget 2.50 --no-upload -q -v");
        let Command::Run(args) = cmd else { panic!("not run") };
        assert_eq!(args.mission, PathBuf::from("m.md"));
        assert_eq!(args.repo, Some(PathBuf::from("/r")));
        assert!(args.allow_unchecked && args.quiet && args.verbose && args.no_upload);
        assert_eq!(args.runtime, Some(Runtime::Codex));
        assert_eq!(args.ask, Some(AskMode::Nika));
        assert_eq!(args.nika_channel.as_deref(), Some("#runs"));
        assert_eq!(args.budget_cents, Some(250));
        assert_eq!(args.sandbox, SandboxFlags::default());
    }

    #[test]
    fn run_defaults_leave_the_ask_mode_and_budget_open_and_upload_on() {
        let Command::Run(args) = command("run m.md") else { panic!("not run") };
        assert_eq!((args.ask, args.budget_cents), (None, None));
        assert!(!args.quiet && !args.allow_unchecked);
        assert!(!args.no_upload, "uploading is on unless switched off");
    }

    #[test]
    fn no_upload_belongs_to_run_and_resume_only() {
        let Command::Resume(resume) = command("resume r1 --no-upload") else { panic!("not resume") };
        assert!(resume.no_upload);
        let Command::Resume(plain) = command("resume r1") else { panic!("not resume") };
        assert!(!plain.no_upload);
        assert!(parse("status r1 --no-upload").unwrap_err().contains("unknown flag --no-upload"));
        assert!(parse("plan x --no-upload").unwrap_err().contains("unknown flag --no-upload"));
        assert!(parse("adopt m.md --no-upload").unwrap_err().contains("unknown flag --no-upload"));
        assert!(parse("eval run cases --no-upload").unwrap_err().contains("unknown flag --no-upload"));
    }

    #[test]
    fn run_rejects_bad_values_and_unknown_flags() {
        assert!(parse("run m.md --runtime gpt").unwrap_err().contains("claude or codex"));
        assert!(parse("run m.md --ask maybe").unwrap_err().contains("terminal, nika or none"));
        assert!(parse("run m.md --bogus").unwrap_err().contains("unknown flag --bogus"));
        assert!(parse("run m.md --repo").unwrap_err().contains("needs a value"));
        assert!(parse("run").unwrap_err().contains("needs a mission file"));
    }

    #[test]
    fn a_budget_is_dollars_read_as_whole_cents() {
        assert_eq!(parse_budget("5"), Ok(500));
        assert_eq!(parse_budget("0.50"), Ok(50));
        assert_eq!(parse_budget("$12.5"), Ok(1250));
        assert_eq!(parse_budget(" 0.01 "), Ok(1));
        assert_eq!(parse_budget("1e2"), Ok(10_000));
        assert_eq!(parse_budget("0.004"), Err("less than one cent: `0.004`".to_string()));
        assert_eq!(parse_budget("0.005"), Ok(1), "half a cent rounds up to a whole one");
    }

    #[test]
    fn a_budget_that_is_not_a_positive_amount_is_refused() {
        for bad in ["", "abc", "0", "0.00", "-1", "-0.5", "nan", "inf", "-inf", "1,5", "5 dollars", "$", "$$5", "$-5"] {
            let why = parse_budget(bad).unwrap_err();
            assert!(why.contains("positive amount of dollars") || why.contains("less than one cent"), "`{bad}`: {why}");
        }
        assert!(parse_budget("99999999999999").unwrap_err().contains("too large"));
    }

    #[test]
    fn budget_flags_on_run_resume_and_eval_run_set_cents_and_bad_ones_are_usage_errors() {
        let Command::Resume(resume) = command("resume r1 --budget=0.25") else { panic!("not resume") };
        assert_eq!(resume.budget_cents, Some(25));
        let Command::EvalRun(eval) = command("eval run cases --budget 10") else { panic!("not eval run") };
        assert_eq!(eval.budget_cents, Some(1000));
        for line in ["run m.md --budget 0", "run m.md --budget abc", "resume r1 --budget -3", "eval run cases --budget nan"] {
            let why = parse(line).unwrap_err();
            assert!(why.starts_with("--budget: not a positive amount of dollars"), "`{line}`: {why}");
        }
        assert!(parse("run m.md --budget").unwrap_err().contains("--budget needs a value"));
        assert!(parse("plan x --budget 5").unwrap_err().contains("unknown flag --budget"), "plan does not spend through the engine");
        assert!(parse("adopt m.md --budget 5").unwrap_err().contains("unknown flag --budget"), "adopt does not spend through the engine");
        assert!(parse("eval compare a.json b.json --budget 5").is_err());
    }

    #[test]
    fn resume_takes_a_run_and_the_asking_and_printing_flags() {
        assert_eq!(
            command("resume run_1 --runtime codex --ask none --crew-channel=#runs -q -v"),
            Command::Resume(ResumeArgs {
                run: "run_1".into(),
                runtime: Some(Runtime::Codex),
                ask: Some(AskMode::None),
                nika_channel: Some("#runs".into()),
                budget_cents: None,
                no_upload: false,
                sandbox: SandboxFlags::default(),
                quiet: true,
                verbose: true
            })
        );
        assert_eq!(
            command("resume run_1"),
            Command::Resume(ResumeArgs {
                run: "run_1".into(),
                runtime: None,
                ask: None,
                nika_channel: None,
                budget_cents: None,
                no_upload: false,
                sandbox: SandboxFlags::default(),
                quiet: false,
                verbose: false
            })
        );
        assert!(parse("resume").unwrap_err().contains("needs a run"));
        assert!(parse("resume a b").is_err());
        assert!(parse("resume a --repo /r").unwrap_err().contains("unknown flag --repo"));
    }

    #[test]
    fn place_flags_work_before_and_after_the_command() {
        let d = dirs("--runs-dir /a status r1 --worktrees-dir=/b --personas-dir /c --prices /d.json");
        assert_eq!(d.runs, Some("/a".into()));
        assert_eq!(d.worktrees, Some("/b".into()));
        assert_eq!(d.personas, Some("/c".into()));
        assert_eq!(d.prices, Some("/d.json".into()));
        assert!(d.skills.is_empty());
    }

    #[test]
    fn skills_dir_can_be_repeated_and_keeps_its_order() {
        let d = dirs("run m.md --skills-dir /one --skills-dir=/two --skills-dir /three");
        assert_eq!(d.skills, [PathBuf::from("/one"), PathBuf::from("/two"), PathBuf::from("/three")]);
        let d = dirs("--skills-dir /before status r1 --skills-dir /after");
        assert_eq!(d.skills, [PathBuf::from("/before"), PathBuf::from("/after")], "before or after the command");
        assert!(parse("runs --skills-dir").unwrap_err().contains("--skills-dir needs a value"));
    }

    #[test]
    fn prices_needs_a_value() {
        assert!(parse("runs --prices").unwrap_err().contains("--prices needs a value"));
    }

    #[test]
    fn status_watch_timeline_and_runs() {
        assert_eq!(command("status r1 --json"), Command::Status { run: "r1".into(), json: true });
        assert_eq!(command("watch r1"), Command::Watch { run: "r1".into(), json: false, verbose: false });
        assert_eq!(command("watch r1 --json --verbose"), Command::Watch { run: "r1".into(), json: true, verbose: true });
        assert_eq!(command("timeline r1"), Command::Timeline { run: "r1".into(), json: false });
        assert_eq!(command("timeline r1 --json"), Command::Timeline { run: "r1".into(), json: true });
        assert_eq!(command("runs"), Command::Runs { json: false, in_motion: false });
        assert_eq!(command("runs --json"), Command::Runs { json: true, in_motion: false });
        assert_eq!(command("runs --in-motion"), Command::Runs { json: false, in_motion: true });
        assert_eq!(command("runs --json --in-motion"), Command::Runs { json: true, in_motion: true });
        assert!(parse("runs extra").is_err());
        assert!(parse("status").is_err());
        assert!(parse("status a b").is_err());
        assert!(parse("timeline r1 --verbose").is_err());
    }

    #[test]
    fn plan_takes_a_goal_and_its_flags() {
        assert_eq!(
            command("plan add-a-parser --repo /r --runtime codex --out m.md"),
            Command::Plan(PlanArgs { goal: "add-a-parser".into(), repo: Some("/r".into()), runtime: Some(Runtime::Codex), out: Some("m.md".into()) })
        );
        let args: Vec<String> = ["plan", "add a parser for csv", "--out=m.md"].iter().map(|s| s.to_string()).collect();
        let Ok(Parsed::Invocation { command: Command::Plan(plan), .. }) = parse_args(&args) else { panic!("did not parse") };
        assert_eq!(plan.goal, "add a parser for csv");
        assert_eq!(plan.out, Some("m.md".into()));
        let loose: Command = command("plan add a parser");
        assert_eq!(loose, Command::Plan(PlanArgs { goal: "add a parser".into(), repo: None, runtime: None, out: None }));
        assert!(parse("plan").unwrap_err().contains("needs a goal"));
        assert!(parse("plan x --runtime gpt").is_err());
        assert!(parse("plan x --bogus").is_err());
    }

    #[test]
    fn adopt_takes_one_mission_and_its_flags() {
        assert_eq!(
            command("adopt old.md --repo /r --runtime codex --out new.md --force"),
            Command::Adopt(AdoptArgs { mission: "old.md".into(), repo: Some("/r".into()), runtime: Some(Runtime::Codex), out: Some("new.md".into()), force: true })
        );
        assert_eq!(
            command("adopt old.md --out=new.md"),
            Command::Adopt(AdoptArgs { mission: "old.md".into(), repo: None, runtime: None, out: Some("new.md".into()), force: false })
        );
        assert_eq!(command("--prices /p.json adopt old.md"), Command::Adopt(AdoptArgs { mission: "old.md".into(), repo: None, runtime: None, out: None, force: false }));
        assert!(parse("adopt").unwrap_err().contains("needs a mission file"));
        assert!(parse("adopt a.md b.md").unwrap_err().contains("takes one argument"));
        assert!(parse("adopt m.md --runtime gpt").is_err());
        assert!(parse("adopt m.md --out").unwrap_err().contains("--out needs a value"));
        assert!(parse("adopt m.md --sandbox off").unwrap_err().contains("unknown flag --sandbox"), "the planner is always read-only");
        assert!(parse("adopt m.md --bogus").unwrap_err().contains("nk adopt: unknown flag --bogus"));
    }

    #[test]
    fn answers_takes_an_optional_config_and_nothing_else() {
        assert_eq!(command("answers"), Command::Answers { config: None });
        assert_eq!(command("answers --config /s.json"), Command::Answers { config: Some("/s.json".into()) });
        assert_eq!(command("answers --config=/s.json"), Command::Answers { config: Some("/s.json".into()) });
        assert!(parse("answers now").unwrap_err().contains("takes no arguments"));
        assert!(parse("answers --json").unwrap_err().contains("unknown flag --json"));
        assert!(parse("answers --config").unwrap_err().contains("--config needs a value"));
        assert!(USAGE.contains("nk answers [--config FILE]"));
    }

    fn serve_args(config: Option<&str>, check: bool) -> Command {
        Command::Serve(ServeArgs { config: config.map(PathBuf::from), check, sandbox: SandboxFlags::default(), runs_at_once: None })
    }

    #[test]
    fn serve_takes_runs_at_once_as_written_and_the_usage_names_it() {
        let Command::Serve(args) = command("serve --runs-at-once 3") else { panic!("not serve") };
        assert_eq!(args.runs_at_once.as_deref(), Some("3"));
        let Command::Serve(args) = command("serve --runs-at-once=two --config /s.json") else { panic!("not serve") };
        assert_eq!((args.runs_at_once.as_deref(), args.config), (Some("two"), Some("/s.json".into())), "kept as it was written: whoever settles it refuses it by name");
        let Command::Serve(args) = command("serve") else { panic!("not serve") };
        assert_eq!(args.runs_at_once, None);
        assert!(parse("serve --runs-at-once").unwrap_err().contains("--runs-at-once needs a value"));
        assert!(USAGE.contains("[--runs-at-once N]"));
    }

    #[test]
    fn serve_and_serve_check_take_an_optional_config() {
        assert_eq!(command("serve"), serve_args(None, false));
        assert_eq!(command("serve --config /s.json"), serve_args(Some("/s.json"), false));
        assert_eq!(command("serve check"), serve_args(None, true));
        assert_eq!(command("serve check --config=/s.json"), serve_args(Some("/s.json"), true));
        assert_eq!(command("serve --config /s.json check"), serve_args(Some("/s.json"), true));
        assert!(parse("serve start").unwrap_err().contains("no arguments, or `check`"));
        assert!(parse("serve check now").is_err());
        assert!(parse("serve --config").unwrap_err().contains("--config needs a value"));
        assert!(parse("serve --bogus").unwrap_err().contains("unknown flag --bogus"));
    }

    #[test]
    fn prune_takes_a_repo_and_the_two_switches_and_no_words() {
        assert_eq!(command("prune"), Command::Prune(PruneArgs { repo: None, dry_run: false, force: false }));
        assert_eq!(
            command("prune --repo /r --dry-run --force"),
            Command::Prune(PruneArgs { repo: Some("/r".into()), dry_run: true, force: true })
        );
        assert_eq!(command("prune --repo=/r"), Command::Prune(PruneArgs { repo: Some("/r".into()), dry_run: false, force: false }));
        assert!(parse("prune /r").unwrap_err().contains("takes no arguments, only flags; got `/r`"));
        assert!(parse("prune --bogus").unwrap_err().contains("unknown flag --bogus"));
        assert!(parse("prune --repo").unwrap_err().contains("--repo needs a value"));
    }

    #[test]
    fn eval_run_and_compare() {
        assert_eq!(
            command("eval run cases --trials 3 --out r.json --ask none --quiet"),
            Command::EvalRun(EvalRunArgs {
                cases_dir: "cases".into(),
                trials: Some(3),
                out: Some("r.json".into()),
                ask: Some(AskMode::None),
                budget_cents: None,
                sandbox: SandboxFlags::default(),
                quiet: true,
                only: vec![]
            })
        );
        assert_eq!(command("eval compare a.json b.json"), Command::EvalCompare { before: "a.json".into(), after: "b.json".into() });
        assert!(parse("eval run cases --trials 0").is_err());
        assert!(parse("eval run cases --trials x").is_err());
        assert!(parse("eval compare a.json").is_err());
        assert!(parse("eval").is_err());
        assert!(parse("eval frobnicate x").is_err());
    }

    #[test]
    fn eval_only_can_be_repeated_and_written_with_an_equals_sign() {
        let Command::EvalRun(args) = command("eval run cases --only add-parser --only=fix-bug --only add-parser") else { panic!("not eval run") };
        assert_eq!(args.only, ["add-parser", "fix-bug", "add-parser"]);
        let Command::EvalRun(none) = command("eval run cases") else { panic!("not eval run") };
        assert!(none.only.is_empty());
        assert!(parse("eval run cases --only").unwrap_err().contains("--only needs a value"));
        assert!(parse("eval run cases --only=").unwrap_err().contains("needs a case name"));
        assert!(parse("eval compare a.json b.json --only x").is_err(), "--only belongs to eval run");
    }

    #[test]
    fn unknown_commands_are_named() {
        assert_eq!(parse("frobnicate").unwrap_err(), "unknown command `frobnicate`");
    }

    #[test]
    fn the_usage_text_names_the_new_commands_and_settings() {
        for word in [
            "nk stats",
            "nk deliver",
            "nk doctor",
            "nk adopt <mission.md>",
            "--even-if-not-accepted",
            "--again",
            "--window",
            "NK_GH_BIN",
            "--sandbox on|off",
            "--writable",
            "--readable",
            "--hide PATH",
            "--pass-env NAME",
            "NK_SANDBOX",
            "NK_WRITABLE_DIRS",
            "NK_READABLE",
            "NK_HIDE",
            "\"hide\"",
            "NK_PASS_ENV",
            "\"pass_env\"",
            "--baseline off|record|require|proof",
            "NK_BASELINE",
            "--reviews read-only|run",
            "NK_REVIEWS",
            "nika run patch",
            "nika run delivered",
            "NK_NIKA_BIN",
        ] {
            assert!(USAGE.contains(word), "usage should mention {word}");
        }
    }

    #[test]
    fn the_help_calls_the_app_nanika_and_its_program_nika() {
        let flat = USAGE.split_whitespace().collect::<Vec<_>>().join(" ");
        for said in [
            "the Nanika server, the delivery is recorded there too",
            "(claude, codex, nika, git, gh, bash)",
            "and whether Nanika answers",
            "Nanika credentials",
            "nk serve runs nk as a Nanika agent",
            "proves `nika members` works as the agent",
            "go to Nanika and so does its whole event trace (`nika run create` and `nika run append`)",
            "a `nika` program too old to have `run` commands",
        ] {
            assert!(flat.contains(said), "usage should say `{said}`");
        }
        for gone in ["the Crew server", "`crew ", "Crew credentials", "Crew agent", "to Crew", "Crew answers", "NK_CREW_BIN, NK_GIT_BIN"] {
            assert!(!flat.contains(gone), "usage should no longer say `{gone}`");
        }
    }

    #[test]
    fn the_help_says_a_merge_or_a_pull_request_needs_into_when_the_run_wrote_down_no_target() {
        let flat = USAGE.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("A merge or a pull request needs --into when the run wrote down no target branch"), "{flat}");
        assert!(!flat.contains("--into (default: the base branch)"), "the old promise is gone");
    }

    #[test]
    fn the_line_that_explains_hide_says_its_one_exception_and_the_doctor_takes_config() {
        let flat = USAGE.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("--hide PATH adds any path to that list, so no worker can read it (the one exception: a path that is the worker's own workspace, or above it, is opened for that worker)"),
            "{flat}"
        );
        assert!(flat.contains("nk doctor [--repo FOLDER] [--config FILE]"), "the doctor's usage line takes --config: {flat}");
        assert!(flat.contains("One row says which paths were added to the hidden list by --hide and NK_HIDE and why"), "{flat}");
    }

    #[test]
    fn the_reviews_flag_is_in_the_usage_of_each_command_that_takes_it() {
        for command in ["nk run ", "nk resume ", "nk serve [", "nk eval run "] {
            let start = USAGE.find(command).unwrap_or_else(|| panic!("usage lacks {command}"));
            let block: String = USAGE[start..].lines().take_while(|l| l.starts_with(command) || l.starts_with("         ")).collect::<Vec<_>>().join(" ");
            assert!(block.contains("--reviews read-only|run"), "{command}: {block}");
        }
    }

    #[test]
    fn the_pass_env_and_hide_flags_are_in_the_usage_of_each_command_that_takes_readable() {
        for command in ["nk run ", "nk resume ", "nk doctor ", "nk serve [", "nk eval run "] {
            let start = USAGE.find(command).unwrap_or_else(|| panic!("usage lacks {command}"));
            let block: String = USAGE[start..].lines().take_while(|l| l.starts_with(command) || l.starts_with("         ")).collect::<Vec<_>>().join(" ");
            assert!(block.contains("--readable PATH") && block.contains("--pass-env NAME") && block.contains("--hide PATH"), "{command}: {block}");
        }
    }

    #[test]
    fn pass_env_is_read_by_every_command_that_takes_readable_with_a_space_or_an_equals_sign() {
        let tail = "--pass-env GH_TOKEN --pass-env=AWS_PROFILE --pass-env GH_TOKEN";
        let want = vec!["GH_TOKEN".to_string(), "AWS_PROFILE".to_string()];
        let Command::Run(run) = command(&format!("run m.md {tail}")) else { panic!("not run") };
        assert_eq!(run.sandbox.pass_env, want, "each name once, in the order given");
        let Command::Resume(resume) = command(&format!("resume r1 {tail}")) else { panic!("not resume") };
        assert_eq!(resume.sandbox.pass_env, want);
        let Command::EvalRun(eval) = command(&format!("eval run cases {tail}")) else { panic!("not eval run") };
        assert_eq!(eval.sandbox.pass_env, want);
        let Command::Serve(serve) = command(&format!("serve {tail}")) else { panic!("not serve") };
        assert_eq!(serve.sandbox.pass_env, want);
        let Command::Doctor(doctor) = command(&format!("doctor {tail}")) else { panic!("not doctor") };
        assert_eq!(doctor.sandbox.pass_env, want);
        let Command::Run(none) = command("run m.md") else { panic!("not run") };
        assert!(none.sandbox.pass_env.is_empty());
    }

    #[test]
    fn pass_env_belongs_only_to_the_commands_with_the_sandbox_flags_and_a_bad_name_is_a_usage_error() {
        assert!(parse("plan x --pass-env GH_TOKEN").unwrap_err().contains("unknown flag --pass-env"));
        assert!(parse("adopt m.md --pass-env GH_TOKEN").unwrap_err().contains("unknown flag --pass-env"));
        assert!(parse("eval compare a.json b.json --pass-env GH_TOKEN").is_err());
        assert!(parse("run m.md --pass-env").unwrap_err().contains("--pass-env needs a value"));
        for bad in ["--pass-env=", "--pass-env=A=b", "--pass-env=A:B", "--pass-env=A_B_C=secret"] {
            let why = parse(&format!("run m.md {bad}")).unwrap_err();
            assert!(why.starts_with("--pass-env "), "`{bad}`: {why}");
            assert!(!why.contains("secret"), "a value is never echoed: {why}");
        }
    }

    #[test]
    fn a_refused_pass_env_never_repeats_what_it_was_given() {
        // The text before an `=` is not a name that is safe to show either: it may be an address
        // with a password in it.
        let why = parse("run m.md --pass-env=https://user:pw@host=x").unwrap_err();
        assert!(why.starts_with("--pass-env "), "{why}");
        for piece in ["https", "user", "pw@host"] {
            assert!(!why.contains(piece), "`{piece}` was repeated: {why}");
        }
    }
}
