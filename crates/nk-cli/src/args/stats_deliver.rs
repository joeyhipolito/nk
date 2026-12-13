//! Reading the flags of `nk stats`, `nk deliver`, `nk doctor` and the sandbox, baseline and
//! reviews flags. They live in their own file so the parser in `args.rs` stays readable; this
//! is part of that module and shares its parser.

use super::{Command, Parser, Token};
use crate::cost::parse_carry_chars;
use crate::deliver::{DeliverArgs, DeliverMode};
use crate::doctor::DoctorArgs;
use crate::effort::EffortArgs;
use crate::sandbox::{SandboxFlags, parse_baseline, parse_hide_path, parse_mode, parse_reviews};
use crate::stats::{StatsArgs, StatsView};
use nk_deliver::MergeStyle;
use nk_stats::{Bucket, Window};
use nk_worker::Effort;
use std::path::PathBuf;

impl Parser {
    /// `nk effort report [--since DAYS] [--json]`.
    pub(super) fn effort(&mut self) -> Result<Command, String> {
        let (mut report, mut since_days, mut json) = (false, None::<u64>, false);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(w) if !report && w == "report" => report = true,
                Token::Word(w) => return Err(format!("nk effort takes `report`; got `{w}`")),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--json" => json = true,
                    "--since" => {
                        let text = self.value(&flag, inline)?;
                        since_days = Some(
                            text.trim()
                                .parse::<u64>()
                                .ok()
                                .filter(|days| *days >= 1)
                                .ok_or_else(|| format!("--since must be a whole number of days, 1 or more, not `{}`", text.trim()))?,
                        );
                    }
                    _ => {
                        if !self.global(&flag, inline)? {
                            return Err(format!("nk effort: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        if !report {
            return Err("nk effort needs a subcommand: `nk effort report`".to_string());
        }
        Ok(Command::EffortReport(EffortArgs { since_days, json }))
    }

    /// `nk stats [trend [--by day|week] | oddities] [--window W] [--json]`.
    pub(super) fn stats(&mut self) -> Result<Command, String> {
        let (mut word, mut by, mut window, mut json) = (None::<String>, None::<Bucket>, Window::All, false);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(w) if word.is_none() && (w == "trend" || w == "oddities") => word = Some(w),
                Token::Word(w) => return Err(format!("nk stats takes `trend`, `oddities` or nothing; got `{w}`")),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--json" => json = true,
                    "--window" => window = self.window(&flag, inline)?,
                    "--by" => {
                        let text = self.value(&flag, inline)?;
                        by = Some(match text.as_str() {
                            "day" => Bucket::Day,
                            "week" => Bucket::Week,
                            other => return Err(format!("--by must be day or week, not `{other}`")),
                        });
                    }
                    _ => {
                        if !self.global(&flag, inline)? {
                            return Err(format!("nk stats: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        let view = match (word.as_deref(), by) {
            (Some("trend"), by) => StatsView::Trend(by.unwrap_or(Bucket::Day)),
            (_, Some(_)) => return Err("--by belongs to `nk stats trend`".to_string()),
            (Some(_), None) => StatsView::Oddities,
            (None, None) => StatsView::Summary,
        };
        Ok(Command::Stats(StatsArgs { view, window, json }))
    }

    /// The value of `--window`: `all`, `last 7 days` or `last 20 runs`. It may be written as
    /// one quoted argument, or loosely as `--window last 7 days`.
    fn window(&mut self, flag: &str, inline: Option<String>) -> Result<Window, String> {
        let mut text = self.value(flag, inline)?;
        if text.trim().eq_ignore_ascii_case("last") {
            for _ in 0..2 {
                match self.tokens.get(self.pos) {
                    Some(next) if !next.starts_with('-') => {
                        text.push(' ');
                        text.push_str(next);
                        self.pos += 1;
                    }
                    _ => break,
                }
            }
        }
        text.parse::<Window>().map_err(|fault| format!("--window: {fault}"))
    }

    /// `nk deliver <run> (--patch [FILE] | --merge [--squash|--merge-commit] | --pr)
    /// [--into BRANCH] [--remote NAME] [--dry-run] [--even-if-not-accepted] [--again] [--json]`.
    pub(super) fn deliver(&mut self) -> Result<Command, String> {
        let mut words = Vec::new();
        // `--patch` may be given a file: written `--patch=FILE`, or as the word after it. The
        // index in `words` of that following word is kept, because when there is also a run
        // word the following one is the file, and when there is not it is the run.
        let mut patch: Option<(Option<usize>, Option<PathBuf>)> = None;
        let (mut merge, mut pr) = (false, false);
        let (mut squash, mut merge_commit) = (false, false);
        let (mut into, mut remote) = (None::<String>, None::<String>);
        let (mut dry_run, mut insist, mut again, mut json) = (false, false, false, false);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => words.push(word),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--patch" => {
                        if patch.is_some() {
                            return Err("--patch was given twice".to_string());
                        }
                        patch = Some(match inline {
                            Some(value) => (None, Some(PathBuf::from(value))),
                            None => {
                                let next_is_word = self.tokens.get(self.pos).is_some_and(|t| !t.starts_with('-'));
                                (next_is_word.then_some(words.len()), None)
                            }
                        });
                    }
                    "--merge" => merge = true,
                    "--pr" => pr = true,
                    "--squash" => squash = true,
                    "--merge-commit" => merge_commit = true,
                    "--into" => into = Some(self.value(&flag, inline)?),
                    "--remote" => remote = Some(self.value(&flag, inline)?),
                    "--dry-run" => dry_run = true,
                    "--even-if-not-accepted" => insist = true,
                    "--again" => again = true,
                    "--json" => json = true,
                    _ => {
                        if !self.global(&flag, inline)? {
                            return Err(format!("nk deliver: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        let chosen = usize::from(patch.is_some()) + usize::from(merge) + usize::from(pr);
        if chosen != 1 {
            return Err("nk deliver needs exactly one of --patch, --merge or --pr".to_string());
        }
        if (squash || merge_commit) && !merge {
            return Err("--squash and --merge-commit belong to --merge".to_string());
        }
        if squash && merge_commit {
            return Err("--squash and --merge-commit cannot be used together".to_string());
        }
        if into.is_some() && patch.is_some() {
            return Err("--into belongs to --merge and --pr, not --patch".to_string());
        }
        if remote.is_some() && !pr {
            return Err("--remote belongs to --pr".to_string());
        }
        let mut out = None;
        let run = match (patch.as_ref().and_then(|(at, _)| *at), words.len()) {
            (Some(at), 2) => {
                out = Some(PathBuf::from(words.remove(at)));
                words.remove(0)
            }
            _ => match words.len() {
                0 => return Err("nk deliver needs a run".to_string()),
                1 => words.remove(0),
                n => return Err(format!("nk deliver takes one run; got {n} words (write --patch=FILE to name the file)")),
            },
        };
        let mode = if let Some((_, file)) = patch {
            DeliverMode::Patch(file.or(out))
        } else if merge {
            DeliverMode::Merge { style: if merge_commit { MergeStyle::MergeCommit } else { MergeStyle::Squash }, into }
        } else {
            DeliverMode::PullRequest { into, remote }
        };
        Ok(Command::Deliver(DeliverArgs { run, mode, dry_run, even_if_not_accepted: insist, again, json }))
    }

    /// `nk doctor [--repo FOLDER] [--config FILE] [--workers] [--json] [sandbox flags]`. `--workers` starts each runtime's real worker once
    /// (a few tokens); without it no worker is started. The baseline and the
    /// reviews are not doctor settings, so `--baseline` and `--reviews` are refused here.
    /// `--config` names the `nk serve` settings file whose own files and `"hide"` list are added to
    /// the hidden paths, as `nk serve` adds them for its workers.
    pub(super) fn doctor(&mut self) -> Result<Command, String> {
        let (mut repo, mut config, mut json, mut sandbox, mut workers) = (None, None, false, SandboxFlags::default(), false);
        while let Some(token) = self.next_token() {
            match token {
                Token::Word(word) => return Err(format!("nk doctor takes no arguments, only flags; got `{word}`")),
                Token::Flag(flag, inline) => match flag.as_str() {
                    "--repo" => repo = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--config" => config = Some(PathBuf::from(self.value(&flag, inline)?)),
                    "--json" => json = true,
                    "--workers" => workers = true,
                    "--baseline" | "--reviews" => return Err(format!("nk doctor: unknown flag {flag}")),
                    _ => {
                        if !self.other(Some(&mut sandbox), &flag, inline)? {
                            return Err(format!("nk doctor: unknown flag {flag}"));
                        }
                    }
                },
            }
        }
        Ok(Command::Doctor(DoctorArgs { repo, json, sandbox, config, workers }))
    }

    /// The flags that settle how a run is guarded: `--sandbox on|off`, `--writable FOLDER`,
    /// `--readable PATH` and `--hide PATH` (the last three repeatable), `--baseline
    /// off|record|require|proof` and `--reviews read-only|run`. `Ok(false)` means `flag` is not one of
    /// them. (`--pass-env` is read by `Parser::other`, beside this.) A refused `--hide` never
    /// repeats what it was given.
    pub(super) fn sandbox_flag(&mut self, into: &mut SandboxFlags, flag: &str, inline: &Option<String>) -> Result<bool, String> {
        match flag {
            "--sandbox" => {
                let text = self.value(flag, inline.clone())?;
                into.mode = Some(parse_mode(&text).map_err(|why| format!("--sandbox {why}"))?);
            }
            "--writable" => into.writable.push(PathBuf::from(self.value(flag, inline.clone())?)),
            "--readable" => into.readable.push(PathBuf::from(self.value(flag, inline.clone())?)),
            "--hide" => {
                let text = self.value(flag, inline.clone())?;
                let path = parse_hide_path(&text).map_err(|why| format!("--hide {why}"))?;
                if !into.hide.contains(&path) {
                    into.hide.push(path);
                }
            }
            "--baseline" => {
                let text = self.value(flag, inline.clone())?;
                into.baseline = Some(parse_baseline(&text).map_err(|why| format!("--baseline {why}"))?);
            }
            "--reviews" => {
                let text = self.value(flag, inline.clone())?;
                into.reviews = Some(parse_reviews(&text).map_err(|why| format!("--reviews {why}"))?);
            }
            // The cost switches.
            "--terse" => into.cost.terse = Some(parse_mode(&self.value(flag, inline.clone())?).map_err(|why| format!("--terse {why}"))?),
            "--lean-code" => into.cost.lean_code = Some(parse_mode(&self.value(flag, inline.clone())?).map_err(|why| format!("--lean-code {why}"))?),
            "--resume-retry" => into.cost.resume_retry = Some(parse_mode(&self.value(flag, inline.clone())?).map_err(|why| format!("--resume-retry {why}"))?),
            "--effort" => into.cost.effort = Some(Effort::parse(&self.value(flag, inline.clone())?).map_err(|why| format!("--effort {why}"))?),
            "--review-effort" => into.cost.review_effort = Some(Effort::parse(&self.value(flag, inline.clone())?).map_err(|why| format!("--review-effort {why}"))?),
            "--carry-chars" => into.cost.carry_chars = Some(parse_carry_chars(&self.value(flag, inline.clone())?).map_err(|why| format!("--carry-chars {why}"))?),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Parsed, parse_args};
    use super::*;
    use nk_engine::{Baseline, ReviewAccess};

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

    fn stats(line: &str) -> StatsArgs {
        match command(line) {
            Command::Stats(args) => args,
            other => panic!("not stats: {other:?}"),
        }
    }

    fn deliver(line: &str) -> DeliverArgs {
        match command(line) {
            Command::Deliver(args) => args,
            other => panic!("not deliver: {other:?}"),
        }
    }

    #[test]
    fn stats_alone_is_the_summary_of_every_run() {
        assert_eq!(stats("stats"), StatsArgs { view: StatsView::Summary, window: Window::All, json: false });
        assert!(stats("stats --json").json);
    }

    #[test]
    fn stats_windows_are_read_quoted_or_loose() {
        assert_eq!(stats("stats --window all").window, Window::All);
        let quoted: Vec<String> = ["stats", "--window", "last 7 days"].iter().map(|s| s.to_string()).collect();
        let Ok(Parsed::Invocation { command: Command::Stats(a), .. }) = parse_args(&quoted) else { panic!("did not parse") };
        assert_eq!(a.window, Window::LastDays(7));
        assert_eq!(stats("stats --window last 7 days").window, Window::LastDays(7));
        assert_eq!(stats("stats --window last 20 runs --json").window, Window::LastRuns(20));
        assert_eq!(stats("stats trend --window last 1 day").window, Window::LastDays(1));
        assert!(parse("stats --window sometimes").unwrap_err().starts_with("--window: window"));
        assert!(parse("stats --window last").unwrap_err().starts_with("--window: window"));
        assert!(parse("stats --window").unwrap_err().contains("--window needs a value"));
    }

    #[test]
    fn trend_and_oddities_are_views_and_by_belongs_to_trend() {
        assert_eq!(stats("stats trend").view, StatsView::Trend(Bucket::Day));
        assert_eq!(stats("stats trend --by week").view, StatsView::Trend(Bucket::Week));
        assert_eq!(stats("stats --by=day trend").view, StatsView::Trend(Bucket::Day));
        assert_eq!(stats("stats oddities --json"), StatsArgs { view: StatsView::Oddities, window: Window::All, json: true });
        assert!(parse("stats --by day").unwrap_err().contains("belongs to `nk stats trend`"));
        assert!(parse("stats oddities --by day").is_err());
        assert!(parse("stats trend --by month").unwrap_err().contains("day or week"));
        assert!(parse("stats weather").unwrap_err().contains("`trend`, `oddities` or nothing"));
        assert!(parse("stats trend oddities").is_err());
        assert!(parse("stats --bogus").unwrap_err().contains("unknown flag --bogus"));
    }

    #[test]
    fn deliver_needs_exactly_one_way_and_a_run() {
        assert!(parse("deliver r1").unwrap_err().contains("exactly one of --patch, --merge or --pr"));
        assert!(parse("deliver r1 --patch --merge").unwrap_err().contains("exactly one"));
        assert!(parse("deliver r1 --merge --pr").unwrap_err().contains("exactly one"));
        assert!(parse("deliver --merge").unwrap_err().contains("needs a run"));
        assert!(parse("deliver a b --merge").unwrap_err().contains("takes one run"));
        assert!(parse("deliver r1 --merge --bogus").unwrap_err().contains("unknown flag --bogus"));
    }

    #[test]
    fn a_merge_is_squashed_unless_asked_for_a_merge_commit() {
        assert_eq!(deliver("deliver r1 --merge").mode, DeliverMode::Merge { style: MergeStyle::Squash, into: None });
        assert_eq!(deliver("deliver r1 --merge --squash").mode, DeliverMode::Merge { style: MergeStyle::Squash, into: None });
        assert_eq!(
            deliver("deliver r1 --merge --merge-commit --into dev").mode,
            DeliverMode::Merge { style: MergeStyle::MergeCommit, into: Some("dev".into()) }
        );
        assert!(parse("deliver r1 --merge --squash --merge-commit").is_err());
        assert!(parse("deliver r1 --pr --squash").unwrap_err().contains("belong to --merge"));
    }

    #[test]
    fn a_pull_request_takes_a_base_and_a_remote_and_only_it_takes_a_remote() {
        assert_eq!(
            deliver("deliver r1 --pr --into main --remote upstream").mode,
            DeliverMode::PullRequest { into: Some("main".into()), remote: Some("upstream".into()) }
        );
        assert_eq!(deliver("deliver r1 --pr").mode, DeliverMode::PullRequest { into: None, remote: None });
        assert!(parse("deliver r1 --merge --remote x").unwrap_err().contains("belongs to --pr"));
        assert!(parse("deliver r1 --patch --into main").unwrap_err().contains("not --patch"));
        assert!(parse("deliver r1 --pr --into").unwrap_err().contains("--into needs a value"));
    }

    #[test]
    fn the_patch_file_is_optional_and_may_be_written_three_ways() {
        assert_eq!(deliver("deliver r1 --patch").mode, DeliverMode::Patch(None));
        assert_eq!(deliver("deliver --patch r1").mode, DeliverMode::Patch(None), "one word is the run");
        assert_eq!(deliver("deliver r1 --patch=out.patch").mode, DeliverMode::Patch(Some("out.patch".into())));
        let d = deliver("deliver r1 --patch out.patch");
        assert_eq!((d.run.as_str(), d.mode), ("r1", DeliverMode::Patch(Some("out.patch".into()))));
        let d = deliver("deliver --patch /tmp/out run_1");
        assert_eq!((d.run.as_str(), d.mode), ("run_1", DeliverMode::Patch(Some("/tmp/out".into()))));
        let d = deliver("deliver --patch=/tmp/out run_1 --dry-run");
        assert_eq!((d.run.as_str(), d.mode, d.dry_run), ("run_1", DeliverMode::Patch(Some("/tmp/out".into())), true));
        assert!(parse("deliver r1 --patch a --patch b").unwrap_err().contains("given twice"));
    }

    #[test]
    fn the_switches_are_read() {
        let d = deliver("deliver r1 --merge --dry-run --even-if-not-accepted --again --json");
        assert!(d.dry_run && d.even_if_not_accepted && d.again && d.json);
        let d = deliver("deliver r1 --merge");
        assert!(!d.dry_run && !d.even_if_not_accepted && !d.again && !d.json);
    }

    fn flags(mode: Option<bool>, writable: &[&str], readable: &[&str]) -> SandboxFlags {
        SandboxFlags {
            mode,
            writable: writable.iter().map(PathBuf::from).collect(),
            readable: readable.iter().map(PathBuf::from).collect(),
            ..SandboxFlags::default()
        }
    }

    #[test]
    fn the_sandbox_flags_are_read_by_run_resume_eval_run_serve_and_doctor() {
        let want = flags(Some(false), &["/a", "/b"], &["/h/.config/gh"]);
        let tail = "--sandbox off --writable /a --writable=/b --readable /h/.config/gh";
        let Command::Run(run) = command(&format!("run m.md {tail}")) else { panic!("not run") };
        assert_eq!(run.sandbox, want);
        let Command::Resume(resume) = command(&format!("resume r1 {tail}")) else { panic!("not resume") };
        assert_eq!(resume.sandbox, want);
        let Command::EvalRun(eval) = command(&format!("eval run cases {tail}")) else { panic!("not eval run") };
        assert_eq!(eval.sandbox, want);
        let Command::Serve(serve) = command(&format!("serve {tail}")) else { panic!("not serve") };
        assert_eq!(serve.sandbox, want);
        let Command::Doctor(doctor) = command(&format!("doctor {tail}")) else { panic!("not doctor") };
        assert_eq!(doctor.sandbox, want);
        let Command::Run(on) = command("run m.md --sandbox=ON") else { panic!("not run") };
        assert_eq!(on.sandbox.mode, Some(true));
    }

    #[test]
    fn hide_is_read_by_every_command_that_takes_readable_repeatable_with_a_space_or_an_equals_sign() {
        let tail = "--hide /h/a --hide=/h/b --hide /h/a";
        let want: Vec<PathBuf> = ["/h/a", "/h/b"].iter().map(PathBuf::from).collect();
        let Command::Run(run) = command(&format!("run m.md {tail}")) else { panic!("not run") };
        assert_eq!(run.sandbox.hide, want, "each path once, in the order given");
        let Command::Resume(resume) = command(&format!("resume r1 {tail}")) else { panic!("not resume") };
        assert_eq!(resume.sandbox.hide, want);
        let Command::EvalRun(eval) = command(&format!("eval run cases {tail}")) else { panic!("not eval run") };
        assert_eq!(eval.sandbox.hide, want);
        let Command::Serve(serve) = command(&format!("serve {tail}")) else { panic!("not serve") };
        assert_eq!(serve.sandbox.hide, want);
        let Command::Doctor(doctor) = command(&format!("doctor {tail}")) else { panic!("not doctor") };
        assert_eq!(doctor.sandbox.hide, want);
        let Command::Run(none) = command("run m.md") else { panic!("not run") };
        assert!(none.sandbox.hide.is_empty());
    }

    #[test]
    fn a_bad_hide_is_a_usage_error_that_never_repeats_it_and_other_commands_refuse_the_flag() {
        assert!(parse("run m.md --hide").unwrap_err().contains("--hide needs a value"));
        let why = parse("run m.md --hide=").unwrap_err();
        assert!(why.starts_with("--hide ") && why.contains("needs a path"), "{why}");
        for line in ["status r1 --hide /a", "plan x --hide /a", "runs --hide /a", "prune --hide /a", "stats --hide /a", "deliver r1 --merge --hide /a", "adopt m.md --hide /a"] {
            assert!(parse(line).unwrap_err().contains("unknown flag --hide"), "{line}");
        }
    }

    #[test]
    fn a_bad_sandbox_mode_and_a_missing_value_are_usage_errors() {
        assert!(parse("run m.md --sandbox maybe").unwrap_err().starts_with("--sandbox must be on or off, not `maybe`"));
        assert!(parse("run m.md --sandbox").unwrap_err().contains("--sandbox needs a value"));
        assert!(parse("run m.md --writable").unwrap_err().contains("--writable needs a value"));
        assert!(parse("doctor --readable").unwrap_err().contains("--readable needs a value"));
    }

    #[test]
    fn the_sandbox_flags_belong_to_the_commands_that_spend_or_inspect_only() {
        for line in [
            "status r1 --sandbox off",
            "plan x --writable /a",
            "runs --readable /a",
            "prune --sandbox on",
            "eval compare a b --sandbox off",
            "stats --writable /a",
            "deliver r1 --merge --sandbox off",
        ] {
            assert!(parse(line).unwrap_err().contains("unknown flag"), "{line}");
        }
    }

    #[test]
    fn the_baseline_flag_is_read_by_run_resume_eval_run_and_serve() {
        let tail = "--baseline require";
        let Command::Run(run) = command(&format!("run m.md {tail}")) else { panic!("not run") };
        assert_eq!(run.sandbox.baseline, Some(Baseline::Require));
        let Command::Resume(resume) = command("resume r1 --baseline=off") else { panic!("not resume") };
        assert_eq!(resume.sandbox.baseline, Some(Baseline::Off));
        let Command::EvalRun(eval) = command(&format!("eval run cases {tail}")) else { panic!("not eval run") };
        assert_eq!(eval.sandbox.baseline, Some(Baseline::Require));
        let Command::Serve(serve) = command("serve --baseline RECORD") else { panic!("not serve") };
        assert_eq!(serve.sandbox.baseline, Some(Baseline::Record));
        let Command::Run(plain) = command("run m.md") else { panic!("not run") };
        assert_eq!(plain.sandbox.baseline, None, "not given means the variable, then the default");
    }

    #[test]
    fn a_bad_baseline_is_a_usage_error_and_other_commands_refuse_the_flag() {
        assert!(parse("run m.md --baseline strict").unwrap_err().starts_with("--baseline must be off, record, require or proof, not `strict`"));
        assert!(parse("run m.md --baseline").unwrap_err().contains("--baseline needs a value"));
        for line in ["status r1 --baseline off", "doctor --baseline off", "plan x --baseline off", "stats --baseline off", "deliver r1 --merge --baseline off", "prune --baseline off"] {
            assert!(parse(line).unwrap_err().contains("unknown flag --baseline"), "{line}");
        }
    }

    #[test]
    fn the_reviews_flag_is_read_by_run_resume_eval_run_and_serve() {
        let Command::Run(run) = command("run m.md --reviews read-only") else { panic!("not run") };
        assert_eq!(run.sandbox.reviews, Some(ReviewAccess::ReadOnly));
        let Command::Resume(resume) = command("resume r1 --reviews=run") else { panic!("not resume") };
        assert_eq!(resume.sandbox.reviews, Some(ReviewAccess::MayRun));
        let Command::EvalRun(eval) = command("eval run cases --reviews RUN") else { panic!("not eval run") };
        assert_eq!(eval.sandbox.reviews, Some(ReviewAccess::MayRun));
        let Command::Serve(serve) = command("serve --reviews read-only") else { panic!("not serve") };
        assert_eq!(serve.sandbox.reviews, Some(ReviewAccess::ReadOnly));
        let Command::Run(plain) = command("run m.md") else { panic!("not run") };
        assert_eq!(plain.sandbox.reviews, None, "not given means the variable, then the default that follows the sandbox");
    }

    #[test]
    fn a_bad_reviews_word_is_a_usage_error_and_other_commands_refuse_the_flag() {
        assert!(parse("run m.md --reviews readonly").unwrap_err().starts_with("--reviews must be read-only or run, not `readonly`"));
        assert!(parse("run m.md --reviews").unwrap_err().contains("--reviews needs a value"));
        for line in ["status r1 --reviews run", "doctor --reviews run", "plan x --reviews run", "stats --reviews run", "deliver r1 --merge --reviews run", "prune --reviews run"] {
            assert!(parse(line).unwrap_err().contains("unknown flag --reviews"), "{line}");
        }
    }

    #[test]
    fn doctor_takes_a_repo_json_and_no_words() {
        let Command::Doctor(plain) = command("doctor") else { panic!("not doctor") };
        assert_eq!(plain, DoctorArgs { repo: None, json: false, sandbox: SandboxFlags::default(), config: None, workers: false });
        let Command::Doctor(full) = command("doctor --repo /r --json") else { panic!("not doctor") };
        assert_eq!((full.repo, full.json), (Some("/r".into()), true));
        assert!(parse("doctor now").unwrap_err().contains("takes no arguments, only flags; got `now`"));
        assert!(parse("doctor --bogus").unwrap_err().contains("unknown flag --bogus"));
        assert!(parse("doctor --repo").unwrap_err().contains("--repo needs a value"));
    }

    #[test]
    fn doctor_starts_no_worker_unless_it_is_given_workers() {
        let Command::Doctor(plain) = command("doctor --json") else { panic!("not doctor") };
        assert!(!plain.workers, "the flag is off unless it is given");
        let Command::Doctor(with) = command("doctor --workers --repo /r") else { panic!("not doctor") };
        assert!(with.workers);
        assert_eq!(with.repo, Some("/r".into()));
        assert!(parse("run m.md --workers").unwrap_err().contains("unknown flag --workers"), "only the doctor takes it");
    }

    #[test]
    fn doctor_takes_the_serve_settings_file_with_config_in_either_spelling() {
        let Command::Doctor(spaced) = command("doctor --config /s/serve.json --hide /h/x") else { panic!("not doctor") };
        assert_eq!((spaced.config, spaced.sandbox.hide), (Some("/s/serve.json".into()), vec![PathBuf::from("/h/x")]));
        let Command::Doctor(equals) = command("doctor --config=/s/serve.json") else { panic!("not doctor") };
        assert_eq!(equals.config, Some("/s/serve.json".into()));
        assert!(parse("doctor --config").unwrap_err().contains("--config needs a value"));
    }
}
