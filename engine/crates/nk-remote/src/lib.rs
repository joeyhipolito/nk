//! nk-remote: a check can run on a machine that is not this Mac. Off unless `remote.json` says so.
//!
//! The settings (`settings`), the one place a program is run with a hard limit (`tool`), what nk knows about the machine
//! (`state`), what is sent (`send`), everything that needs the machine (`there`, with the runner nk carries in `runner.py`),
//! and `RemoteChecker`, a `Checker` that runs what it must here through a `ProcessChecker` and sends the rest. With no settings
//! file nothing in this crate runs and no call is made to any tool.
//!
//! The real `colab` tool spends compute units. Nothing in this crate's tests calls it: they write a stand-in program of their own
//! (`testing`) that keeps "the machine" in a folder and really runs the commands it is given.
#![forbid(unsafe_code)]

mod checker;
mod send;
mod settings;
mod sha256;
mod state;
mod there;
mod tool;
mod unsent;

pub mod testing;

pub use checker::{RemoteChecker, Repos};
pub use send::{Packed, looks_secret, pack};
pub use settings::{AT_ONCE_RANGE, BUILT_IN_NEVER, CONFIG_VAR, FILE, IDLE_RANGE, PART_RANGE, RemoteSettings, RepoRule, command_of, real, repo_key};
pub use state::{CALL_LOCK_FILE, Count, Counts, LOCK_FILE, SlotCopy, SlotUse, State};
pub use there::{AtOnce, IdleStop, Limits, MachineState, RUNNER, Remote, SlotView, Status, StopOutcome, There, Verdict, human_bytes, parse_balance, parse_sessions, scrub};
pub use tool::{Call, CallLock, Called, call, call_serialized};
pub use unsent::{Unsent, Why, look as look_for_unsent};

#[cfg(test)]
mod remote_check_tests;
#[cfg(test)]
mod workspace_git_tests;
#[cfg(test)]
mod unrecorded_workspace_tests;
