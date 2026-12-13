//! Reading the command line of `nk room`. Part of the `args` module, sharing its parser.
//!
//! `nk room run [--name TEXT] [--wait-secs N] -- <command> [args...]`: everything after the first
//! `--` is the command, word for word (a `--help` or a `-v` there belongs to the command, not
//! to nk). `nk room status [--json]`.

use super::{Command, Parser, Token};
use crate::room::RoomRunArgs;

impl Parser {
    /// `nk room run ...` and `nk room status ...`.
    pub(super) fn room(&mut self) -> Result<Command, String> {
        let sub = match self.next_token() {
            Some(Token::Word(word)) => word,
            Some(Token::Flag(flag, _)) => return Err(format!("nk room needs `run` or `status` before {flag}")),
            // `nk room --help`: the caller answers with the usage text.
            None if self.help => return Ok(Command::RoomStatus { json: false }),
            None => return Err("nk room needs a subcommand: `nk room run -- <command> [args...]` or `nk room status`".to_string()),
        };
        match sub.as_str() {
            "run" => self.room_run(),
            "status" => {
                let (words, json, _) = self.words_and_json("room status")?;
                if let Some(word) = words.first() {
                    return Err(format!("nk room status takes no arguments; got `{word}`"));
                }
                Ok(Command::RoomStatus { json })
            }
            "usage" => self.room_usage(),
            other => Err(format!("nk room takes `run`, `status` or `usage`; got `{other}`")),
        }
    }

    /// `nk room usage [--hours N] [--json]`: N is a whole number of hours from 1 to 2160 (24 when not given).
    fn room_usage(&mut self) -> Result<Command, String> {
        let (mut hours, mut json) = (24u64, false);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => return Err(format!("nk room usage takes no arguments; got `{word}`")),
                Token::Flag(flag, _) if flag == "--json" => json = true,
                Token::Flag(flag, inline) if flag == "--hours" => {
                    let text = self.value(&flag, inline)?;
                    hours = text
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|n| (1..=2160).contains(n))
                        .ok_or_else(|| format!("--hours must be a whole number from 1 to 2160, not `{}`", text.trim()))?;
                }
                Token::Flag(flag, _) => return Err(format!("nk room usage: unknown flag {flag}")),
            }
        }
        Ok(Command::RoomUsage { hours, json })
    }

    fn room_run(&mut self) -> Result<Command, String> {
        const NEEDS: &str = "nk room run needs `--` and a command after it: nk room run [--name TEXT] [--wait-secs N] -- <command> [args...]";
        let (mut name, mut wait_secs) = (None::<String>, None::<u64>);
        loop {
            match self.next_token() {
                Some(Token::Word(word)) if word == "--" => break,
                Some(Token::Word(word)) => return Err(format!("nk room run: `{word}` comes before `--`; the command goes after it")),
                Some(Token::Flag(flag, inline)) => match flag.as_str() {
                    "--name" => name = Some(self.value(&flag, inline)?),
                    "--wait-secs" => {
                        let text = self.value(&flag, inline)?;
                        wait_secs = Some(
                            text.trim()
                                .parse::<u64>()
                                .ok()
                                .filter(|secs| (1..=nk_room::MAX_WAIT_SECS).contains(secs))
                                .ok_or_else(|| format!("--wait-secs must be a whole number of seconds from 1 to {}, not `{}`", nk_room::MAX_WAIT_SECS, text.trim()))?,
                        );
                    }
                    _ => return Err(format!("nk room run: unknown flag {flag}")),
                },
                // `nk room run --help` is help, with or without the rest.
                None if self.help => return Ok(Command::RoomStatus { json: false }),
                None => return Err(NEEDS.to_string()),
            }
        }
        // The command is what is left, untouched: `next_token` is not used, so a `--help` in it stays its own.
        let command: Vec<String> = self.tokens[self.pos..].to_vec();
        self.pos = self.tokens.len();
        if command.is_empty() {
            return Err(NEEDS.to_string());
        }
        Ok(Command::RoomRun(RoomRunArgs { name, wait_secs, command }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Parsed, parse_args};
    use super::*;

    fn parse(line: &str) -> Result<Parsed, String> {
        parse_args(&line.split_whitespace().map(str::to_string).collect::<Vec<_>>())
    }

    fn command(line: &str) -> Command {
        match parse(line) {
            Ok(Parsed::Invocation { command, .. }) => command,
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn everything_after_the_double_dash_is_the_command_word_for_word() {
        let Command::RoomRun(args) = command("room run --name my-lane --wait-secs 90 -- cargo test -p x --help -v") else { panic!("not a room run") };
        assert_eq!(args.name.as_deref(), Some("my-lane"));
        assert_eq!(args.wait_secs, Some(90));
        assert_eq!(args.command, ["cargo", "test", "-p", "x", "--help", "-v"], "a --help after `--` is the command's");
    }

    #[test]
    fn a_room_run_with_no_double_dash_or_no_command_is_a_usage_error() {
        for line in ["room run", "room run cargo test", "room run --name x", "room run --", "room run --name x --"] {
            let message = parse(line).err().unwrap_or_default();
            assert!(message.contains("nk room run"), "{line}: {message:?}");
        }
    }

    #[test]
    fn a_bad_wait_and_an_unknown_flag_are_refused_by_name() {
        for line in ["room run --wait-secs 0 -- true", "room run --wait-secs soon -- true", "room run --wait-secs 604801 -- true"] {
            assert!(parse(line).err().unwrap_or_default().contains("--wait-secs"), "{line}");
        }
        assert!(parse("room run --fast -- true").err().unwrap_or_default().contains("--fast"));
    }

    #[test]
    fn the_status_takes_json_and_nothing_else() {
        assert_eq!(command("room status"), Command::RoomStatus { json: false });
        assert_eq!(command("room status --json"), Command::RoomStatus { json: true });
        assert!(parse("room status now").is_err());
        assert!(parse("room").is_err());
        assert!(parse("room sleep").is_err());
    }

    #[test]
    fn the_usage_takes_hours_from_1_to_2160_and_json() {
        assert_eq!(command("room usage"), Command::RoomUsage { hours: 24, json: false });
        assert_eq!(command("room usage --hours 2160 --json"), Command::RoomUsage { hours: 2160, json: true });
        for line in ["room usage --hours 0", "room usage --hours 2161", "room usage --hours soon", "room usage now"] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn help_is_help() {
        assert_eq!(parse("room --help").ok(), Some(Parsed::Help));
        assert_eq!(parse("room run --help").ok(), Some(Parsed::Help));
    }
}
