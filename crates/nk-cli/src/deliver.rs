//! `nk deliver <run>`: takes an accepted run's work the last step (a patch file, a merge, or
//! a pull request) through `nk-deliver`. Nothing is decided here beyond reading the flags,
//! printing, and choosing the exit code. When the run reported to Nanika, a successful delivery
//! is also recorded there (see `wiring::record_in_nika`).

use crate::fmt;
use crate::places::Places;
use crate::runs;
use crate::wiring::record_in_nika;
use nk_deliver::{DELIVERY_FILE, Delivered, Delivery, DryRun, MergeStyle, Mode, Settings, Stat, plan};
use std::path::{Path, PathBuf};

/// How the work is to be delivered, as the flags said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeliverMode {
    /// `--patch [<file or folder>]`; `None` means the current folder.
    Patch(Option<PathBuf>),
    /// `--merge`, squashed (the default) or `--merge-commit`, into `--into <branch>`.
    Merge { style: MergeStyle, into: Option<String> },
    /// `--pr` against `--into <branch>`, pushed through `--remote <name>`.
    PullRequest { into: Option<String>, remote: Option<String> },
}

/// The flags of `nk deliver`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeliverArgs {
    pub run: String,
    pub mode: DeliverMode,
    pub dry_run: bool,
    /// Deliver a run that failed, was cancelled or never finished.
    pub even_if_not_accepted: bool,
    /// Deliver a run that was delivered before; the old record is kept.
    pub again: bool,
    pub json: bool,
}

impl DeliverMode {
    /// The `nk-deliver` mode this asks for.
    fn to_mode(&self) -> Mode {
        match self {
            DeliverMode::Patch(out) => Mode::Patch { out: out.clone().unwrap_or_else(|| PathBuf::from(".")) },
            DeliverMode::Merge { style, into } => Mode::Merge { style: *style, target: into.clone() },
            DeliverMode::PullRequest { into, remote } => Mode::PullRequest { target: into.clone(), remote: remote.clone() },
        }
    }
}

/// The settings `nk-deliver` runs with: the programs from the places, and the two switches.
pub(crate) fn settings_for(args: &DeliverArgs, places: &Places) -> Settings {
    Settings {
        git: places.git_bin.clone(),
        gh: places.gh_bin.clone(),
        allow_unaccepted: args.even_if_not_accepted,
        allow_repeat: args.again,
        ..Settings::default()
    }
}

/// What a delivery was about, which the printed result needs besides the record itself.
pub(crate) struct Subject<'a> {
    /// The run's branch, `nk/<run>`.
    pub branch: &'a str,
    /// The run's folder, where `delivery.json` was written.
    pub run_dir: &'a Path,
    pub commits: usize,
    pub totals: Stat,
}

impl<'a> Subject<'a> {
    fn of(delivery: &'a Delivery) -> Self {
        Subject { branch: &delivery.branch, run_dir: &delivery.run_dir, commits: delivery.commits.len(), totals: delivery.totals }
    }
}

/// What was delivered, in plain lines. A pull request's address is the last line, alone, so
/// a script can take it with `tail -n 1`.
pub(crate) fn delivered_text(subject: &Subject, done: &Delivered) -> String {
    let stat = &subject.totals;
    let size = format!("{}, +{} -{}", fmt::count(stat.files as usize, "file"), stat.insertions, stat.deletions);
    let commits = fmt::count(subject.commits, "commit");
    let target = done.target.as_deref().unwrap_or("the base branch");
    let mut lines = Vec::new();
    match done.mode.as_str() {
        "patch" => {
            let file = done.patch.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
            lines.push(format!("wrote {file} ({commits}; {size})"));
            lines.push(format!("apply it with: git am {file}"));
        }
        "squash" | "merge_commit" => {
            let how = if done.mode == "squash" { "squashed" } else { "merge commit" };
            let commit = done.commit.as_deref().map(fmt::short_commit).unwrap_or_default();
            lines.push(format!("merged {} into {target} as {commit} ({how}; {commits}; {size})", subject.branch));
        }
        _ => {
            let remote = done.remote.as_deref().unwrap_or("origin");
            let pushed = done.pushed_as.as_deref().unwrap_or(subject.branch);
            lines.push(format!("pushed {} to {remote} as {pushed} ({commits}; {size})", subject.branch));
            lines.push(format!("opened a pull request against {target}"));
        }
    }
    lines.push(format!("recorded in {}", subject.run_dir.join(DELIVERY_FILE).display()));
    if let Some(address) = &done.pull_request {
        lines.push(address.clone());
    }
    lines.join("\n")
}

/// The dry run as text: the crate's own rendering, then a line saying nothing was changed
/// (a refusal is shown as the crate words it, `would refuse: …`).
pub(crate) fn dry_run_text(dry: &DryRun) -> String {
    let rendered = dry.render();
    let rendered = rendered.trim_end();
    match &dry.refusal {
        Some(_) => rendered.to_string(),
        None if rendered.is_empty() => "nothing to do".to_string(),
        None => format!("{rendered}\n# dry run: nothing was changed"),
    }
}

/// Runs `nk deliver`. Exit 0 delivered (or, with `--dry-run`, would go ahead), 1 refused or
/// failed, 2 when the run cannot be found.
pub(crate) fn run_deliver(args: &DeliverArgs, places: &Places) -> i32 {
    let log = match runs::resolve_run(&places.runs_dir, &args.run) {
        Ok(path) => path,
        Err(fault) => {
            eprintln!("nk: {fault}");
            return 2;
        }
    };
    let settings = settings_for(args, places);
    let delivery = match plan(&log, args.mode.to_mode(), &settings) {
        Ok(delivery) => delivery,
        Err(fault) => {
            // The crate refuses while planning (not accepted, already delivered, nothing to
            // deliver). A dry run reports that as the refusal it is, with no steps.
            if args.dry_run {
                return print_dry(&DryRun { steps: Vec::new(), refusal: Some(fault.message) }, args.json);
            }
            eprintln!("nk: {fault}");
            return 1;
        }
    };
    for warning in &delivery.warnings {
        eprintln!("warning: {warning}");
    }
    if args.dry_run {
        return print_dry(&delivery.dry_run(), args.json);
    }
    match delivery.apply() {
        Ok(done) => {
            // The work is delivered. Telling Nanika is a courtesy: a failure is a warning only.
            if let Some(warning) = record_in_nika(places, &delivery.run_dir, &done) {
                eprintln!("warning: {warning}");
            }
            if args.json {
                match serde_json::to_string_pretty(&done) {
                    Ok(text) => println!("{text}"),
                    Err(e) => {
                        eprintln!("nk: cannot encode the result: {e}");
                        return 1;
                    }
                }
            } else {
                println!("{}", delivered_text(&Subject::of(&delivery), &done));
            }
            0
        }
        Err(fault) => {
            eprintln!("nk: {fault}");
            1
        }
    }
}

/// Prints a dry run and gives its exit code: 0 when the delivery would go ahead, 1 when it
/// would be refused.
fn print_dry(dry: &DryRun, json: bool) -> i32 {
    if json {
        match serde_json::to_string_pretty(dry) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("nk: cannot encode the dry run: {e}");
                return 1;
            }
        }
    } else {
        println!("{}", dry_run_text(dry));
    }
    i32::from(dry.refusal.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::RunId;

    fn subject() -> Subject<'static> {
        Subject { branch: "nk/run_a", run_dir: Path::new("/runs/run_a"), commits: 1, totals: Stat { files: 2, insertions: 5, deletions: 1 } }
    }

    fn delivered(mode: &str) -> Delivered {
        Delivered {
            run: RunId("run_a".to_string()),
            mode: mode.to_string(),
            at_ms: 0,
            branch: "nk/run_a".to_string(),
            target: Some("main".to_string()),
            commit: None,
            pull_request: None,
            pushed_as: None,
            remote: None,
            patch: None,
        }
    }

    #[test]
    fn flags_become_the_crates_modes() {
        assert_eq!(DeliverMode::Patch(None).to_mode(), Mode::Patch { out: PathBuf::from(".") });
        assert_eq!(DeliverMode::Patch(Some("x.patch".into())).to_mode(), Mode::Patch { out: PathBuf::from("x.patch") });
        assert_eq!(
            DeliverMode::Merge { style: MergeStyle::MergeCommit, into: Some("dev".into()) }.to_mode(),
            Mode::Merge { style: MergeStyle::MergeCommit, target: Some("dev".into()) }
        );
        assert_eq!(
            DeliverMode::PullRequest { into: None, remote: Some("up".into()) }.to_mode(),
            Mode::PullRequest { target: None, remote: Some("up".into()) }
        );
    }

    #[test]
    fn a_patch_says_where_it_went_and_how_to_use_it() {
        let mut done = delivered("patch");
        done.patch = Some("/out/add-greeting.patch".into());
        let text = delivered_text(&subject(), &done);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "wrote /out/add-greeting.patch (1 commit; 2 files, +5 -1)");
        assert_eq!(lines[1], "apply it with: git am /out/add-greeting.patch");
        assert_eq!(lines[2], "recorded in /runs/run_a/delivery.json");
    }

    #[test]
    fn a_merge_names_the_branch_the_new_commit_and_the_style() {
        let mut done = delivered("squash");
        done.commit = Some("1234567890abcdef".to_string());
        let text = delivered_text(&subject(), &done);
        assert!(text.starts_with("merged nk/run_a into main as 12345678 (squashed; 1 commit; 2 files, +5 -1)"), "{text}");
        let mut done = delivered("merge_commit");
        done.commit = Some("abcdef1234567890".to_string());
        let text = delivered_text(&subject(), &done);
        assert!(text.contains("as abcdef12 (merge commit;"), "{text}");
    }

    #[test]
    fn a_pull_requests_address_is_alone_on_the_last_line() {
        let mut done = delivered("pull_request");
        done.pull_request = Some("https://example.test/acme/widgets/pull/7".to_string());
        done.pushed_as = Some("nk/add-greeting-abcdef12".to_string());
        done.remote = Some("origin".to_string());
        let text = delivered_text(&subject(), &done);
        assert_eq!(text.lines().last(), Some("https://example.test/acme/widgets/pull/7"));
        assert!(text.contains("pushed nk/run_a to origin as nk/add-greeting-abcdef12"), "{text}");
        assert!(text.contains("opened a pull request against main"), "{text}");
        assert_eq!(text.lines().filter(|l| l.starts_with("http")).count(), 1);
    }

    #[test]
    fn a_dry_run_ends_by_saying_nothing_changed_and_a_refusal_says_only_why() {
        let ok = DryRun { steps: vec![], refusal: None };
        assert_eq!(dry_run_text(&ok), "nothing to do");
        let refused = DryRun { steps: vec![], refusal: Some("main has uncommitted changes".to_string()) };
        assert_eq!(dry_run_text(&refused), "would refuse: main has uncommitted changes");
        assert_eq!(print_dry(&refused, false), 1);
        assert_eq!(print_dry(&ok, false), 0);
    }

    #[test]
    fn the_two_insist_switches_reach_the_crate_and_the_programs_come_from_the_places() {
        let places = Places {
            runs_dir: "/r".into(),
            worktrees_dir: "/w".into(),
            personas_dir: "/p".into(),
            skills_dirs: vec![],
            prices_file: None,
            claude_bin: "claude".into(),
            codex_bin: "codex".into(),
            nika_bin: "crew".into(),
            git_bin: "/fake/git".into(),
            gh_bin: "/fake/gh".into(),
        };
        let args = DeliverArgs { run: "r".into(), mode: DeliverMode::Patch(None), dry_run: false, even_if_not_accepted: true, again: false, json: false };
        let settings = settings_for(&args, &places);
        assert!(settings.allow_unaccepted && !settings.allow_repeat);
        assert_eq!((settings.git, settings.gh), (PathBuf::from("/fake/git"), PathBuf::from("/fake/gh")));
    }
}
