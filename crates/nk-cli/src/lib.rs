//! The `nk` command: runs Nanika missions with the new engine and shows what they did.
//!
//! This crate only joins the others. Parsing the command line ([`args`]), settling the
//! places ([`places`]) and wiring the real parts ([`wiring`]) are small modules; every line
//! printed comes from a pure function in [`narrate`], [`status`], [`timeline`], [`runs`],
//! [`plan`], [`adopt`], [`prune`], [`serve`], [`stats`], [`deliver`], [`doctor`] or
//! [`mission`], each with its own tests. [`facts`] holds what `status` and `timeline` both
//! say about checks and review warnings, and [`where_line`] what they say about where a run
//! works. [`machine`] names this computer. [`sandbox`] settles how a run is guarded (sandbox
//! and baseline). [`brief`] is `nk brief`, the text a session is given when it starts; it is
//! the one command that does not go through the parser and the places below, because it must
//! never fail.
#![forbid(unsafe_code)]
// Tests may unwrap and panic on a failed expectation.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
// The parsed command line (`Parsed`, `Command`) is built once per process and its variants
// differ in size only because some commands have many flags; boxing them would only add noise.
#![allow(clippy::large_enum_variant)]

mod adopt;
mod args;
mod brief;
mod commands;
mod deliver;
mod doctor;
mod doctor_workers;
#[cfg(test)]
mod doctor_stop_tests;
mod facts;
mod fmt;
mod gate;
mod machine;
mod mission;
mod narrate;
mod places;
mod plan;
mod prune;
mod remote;
mod room;
mod room_usage;
mod in_motion;
mod runs;
mod cost;
mod effort;
#[cfg(test)]
mod effort_tests;
#[cfg(test)]
mod cost_tests;
#[cfg(test)]
mod later_reviews_tests;
mod sandbox;
mod serve;
#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod room_wiring_tests;
#[cfg(test)]
mod wall_wiring_tests;
#[cfg(test)]
mod serve_plans_tests;
#[cfg(test)]
mod serve_rest_tests;
mod stats;
mod status;
mod tiers;
mod timeline;
mod where_line;
mod wiring;

use args::{Parsed, USAGE, parse_args};
use places::Places;

/// Runs `nk` with the arguments after the program name and returns the exit code:
/// 0 accepted, 1 failed, 130 cancelled, 2 for a usage error or an invalid mission.
/// `nk brief` always returns 0, even if something in it panics.
pub fn run_main(args: Vec<String>) -> i32 {
    // The brief is printed into every session's start: a flag it does not know, a place it
    // cannot settle, a store that is missing or a bug of its own must not make that start fail.
    if brief::after_command_word(&args).is_some() {
        return std::panic::catch_unwind(|| brief::run(&args)).unwrap_or(0);
    }
    let (dirs, command) = match parse_args(&args) {
        Ok(Parsed::Help) => {
            println!("{USAGE}");
            return commands::EXIT_OK;
        }
        Ok(Parsed::Invocation { dirs, command }) => (dirs, command),
        Err(message) => {
            eprintln!("nk: {message}\nrun `nk --help` for usage");
            return commands::EXIT_USAGE;
        }
    };
    let places = match Places::resolve(&dirs, &|name| std::env::var(name).ok()) {
        Ok(places) => places,
        Err(fault) => {
            eprintln!("nk: {fault}");
            return commands::EXIT_USAGE;
        }
    };
    commands::dispatch(command, &places)
}
