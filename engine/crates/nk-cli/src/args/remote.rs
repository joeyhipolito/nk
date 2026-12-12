//! Reading the command line of `nk remote`. Part of the `args` module, sharing its parser.
//!
//! `nk remote status`, `nk remote stop`, and `nk remote check [--repo PATH] [--timeout-secs N] -- <command> [args...]`: everything after
//! the first `--` is the command, word for word.

use super::{Command, Parser, Token};
use crate::remote::{DEFAULT_CHECK_SECS, RemoteCheckArgs};
use std::path::PathBuf;

impl Parser {
    /// `nk remote status`, `nk remote stop` and `nk remote check ...`.
    pub(super) fn remote(&mut self) -> Result<Command, String> {
        let sub = match self.next_token() {
            Some(Token::Word(word)) => word,
            Some(Token::Flag(flag, _)) => return Err(format!("nk remote needs `status`, `stop` or `check` before {flag}")),
            // `nk remote --help`: the caller answers with the usage text.
            None if self.help => return Ok(Command::RemoteStatus),
            None => return Err("nk remote needs a subcommand: `nk remote status`, `nk remote stop` or `nk remote check -- <command>`".to_string()),
        };
        match sub.as_str() {
            "status" | "stop" => {
                let words = self.words_only(&format!("remote {sub}"))?;
                if let Some(word) = words.first() {
                    return Err(format!("nk remote {sub} takes no arguments; got `{word}`"));
                }
                Ok(if sub == "status" { Command::RemoteStatus } else { Command::RemoteStop })
            }
            "check" => self.remote_check(),
            other => Err(format!("nk remote takes `status`, `stop` or `check`; got `{other}`")),
        }
    }

    fn remote_check(&mut self) -> Result<Command, String> {
        const NEEDS: &str = "nk remote check needs `--` and a command after it: nk remote check [--repo PATH] [--timeout-secs N] -- <command> [args...]";
        let (mut repo, mut timeout_secs) = (None::<PathBuf>, DEFAULT_CHECK_SECS);
        loop {
            match self.next_token() {
                Some(Token::Word(word)) if word == "--" => break,
                Some(Token::Word(word)) => return Err(format!("nk remote check: `{word}` comes before `--`; the command goes after it")),
                Some(Token::Flag(flag, inline)) => match flag.as_str() {
                    "--repo" => repo = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--timeout-secs" => {
                        let text = self.value(&flag, inline)?;
                        timeout_secs = text
                            .trim()
                            .parse::<u64>()
                            .ok()
                            .filter(|secs| (1..=86_400).contains(secs))
                            .ok_or_else(|| format!("--timeout-secs must be a whole number of seconds from 1 to 86400, not `{}`", text.trim()))?;
                    }
                    _ => return Err(format!("nk remote check: unknown flag {flag}")),
                },
                None if self.help => return Ok(Command::RemoteStatus),
                None => return Err(NEEDS.to_string()),
            }
        }
        // The command is what is left, untouched: a `--help` in it stays its own.
        let command: Vec<String> = self.tokens[self.pos..].to_vec();
        self.pos = self.tokens.len();
        if command.is_empty() {
            return Err(NEEDS.to_string());
        }
        Ok(Command::RemoteCheck(RemoteCheckArgs { repo: repo.unwrap_or_else(|| PathBuf::from(".")), timeout_secs, command }))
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
    fn remote_checks_status_and_stop_take_nothing_and_a_check_takes_the_command_word_for_word() {
        assert_eq!(command("remote status"), Command::RemoteStatus);
        assert_eq!(command("remote stop"), Command::RemoteStop);
        assert!(parse("remote stop now").err().unwrap_or_default().contains("takes no arguments"));
        let Command::RemoteCheck(args) = command("remote check --repo /r/x --timeout-secs 90 -- cargo test -p x --help -v") else { panic!("not a check") };
        assert_eq!((args.repo, args.timeout_secs), (PathBuf::from("/r/x"), 90));
        assert_eq!(args.command, ["cargo", "test", "-p", "x", "--help", "-v"], "a --help after `--` is the command's");
        let Command::RemoteCheck(plain) = command("remote check -- true") else { panic!("not a check") };
        assert_eq!((plain.repo, plain.timeout_secs), (PathBuf::from("."), DEFAULT_CHECK_SECS));
    }

    #[test]
    fn remote_checks_a_bad_remote_command_line_is_refused_by_name() {
        for line in ["remote", "remote sleep", "remote check", "remote check --", "remote check cargo test", "remote check --repo /r"] {
            assert!(parse(line).err().unwrap_or_default().contains("nk remote"), "{line}");
        }
        assert!(parse("remote check --timeout-secs 0 -- true").err().unwrap_or_default().contains("--timeout-secs"));
        assert!(parse("remote check --timeout-secs soon -- true").err().unwrap_or_default().contains("--timeout-secs"));
        assert!(parse("remote check --fast -- true").err().unwrap_or_default().contains("--fast"));
        assert_eq!(parse("remote --help").ok(), Some(Parsed::Help));
        assert_eq!(parse("remote check --help").ok(), Some(Parsed::Help));
    }
}
