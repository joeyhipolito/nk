//! Checks that read the work in a way that cannot tell what they mean to.
//!
//! The engine records an attempt's change as a commit, and only then runs the checks. So by the
//! time a check runs, `git diff` and `git status` with no commit named show nothing, and `HEAD`
//! is the work itself, not the state before it. A check that compares with the state before the
//! work names `$NK_BASE`, the commit the work started from, which the engine sets for every
//! check. What an attempt leaves running is ended with it, and a worker in the sandbox cannot
//! list processes, so a check that looks for one can never pass.
//!
//! [`reading_concerns`] finds these in a mission and says why each cannot do what it means to.
//! They are concerns a person reads before approving, never refusals.
//!
//! ## How a check is read, and what it gets wrong
//!
//! The script is cut into commands the way a shell would (`;`, `|`, `&`, redirections, `$( )`,
//! `<( )`, backticks, newlines), keeping quoted text whole. A command that starts with `git`
//! (after `if`, `then`, `!`, `env`, `VAR=x` and the like) is read by its subcommand:
//!
//! - `git status` is named.
//! - `git diff` is named when no revision stands before the `--` or the end: every word that is
//!   not an option counts as a revision, except `HEAD` and `@` alone, which are the work itself.
//!   `git diff "$NK_BASE" -- f`, `git diff a b` and `git diff a..b` are not named. `git diff
//!   --no-index` and `git diff-index` are not named.
//! - A word with `HEAD:` in it (`git show HEAD:f`, `git cat-file -p HEAD:f`) or `git show` with
//!   `HEAD` as its revision is named as reading HEAD for the state before, unless the same command
//!   names `NK_BASE` or `NK_PHASE_BASE` (a base named by another command, `echo "$NK_BASE"; git show
//!   HEAD:f`, does not count). A check that is not a shell (`["git", "diff", "$NK_BASE"]`) is read as
//!   one command whose words are literal: a `$NK_BASE` in it is the text itself and names nothing.
//! - `pgrep`, `pkill`, `ps` and `killall` as a command are named.
//!
//! What it gets wrong:
//!
//! - `git diff README.md` with no `--` reads the path as a revision, so it is not named (missed).
//! - `git diff HEAD~1 HEAD` and `git show HEAD~1:f` name a commit, so they are not named, though
//!   `HEAD~1` is the state before the work only after exactly one commit (missed).
//! - A command inside a quoted string run by another shell (`bash -c 'pgrep x'`) is one quoted
//!   word and is not read (missed). So is a command built from a variable.
//! - A check that legitimately reads the committed work (`git show HEAD:f | grep -q x`, to prove
//!   what the work wrote) is named; the sentence says it is right if that is what it means
//!   (named although right).
//! - A `git status` or `git diff` that only prints for the person to read, whose result is not
//!   used, is named too (named although harmless).

use crate::concerns::shell_script;
use nk_core::{CheckSpec, MissionSpec, PhaseId, PhaseKind};

/// What one check does that it cannot mean to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Findings {
    /// `git diff` with no commit named, `git status`: shown in the order found, each once.
    uncommitted: Vec<&'static str>,
    /// Reads `HEAD:` or `git show HEAD` as if it were the state before the work.
    head_as_before: bool,
    /// The first of `pgrep`, `pkill`, `ps`, `killall` the check runs.
    process: Option<&'static str>,
    /// A direct argv (no shell) that gives git the text `$NK_BASE` or `$NK_PHASE_BASE`: the variable is not replaced.
    unexpanded: Option<&'static str>,
}

/// The concerns about how the checks of `spec` read the work, one sentence for each, in phase
/// and check order. Pure. A review phase has no checks that matter here; only work phases are read.
pub fn reading_concerns(spec: &MissionSpec) -> Vec<String> {
    let mut out = Vec::new();
    for phase in spec.phases.iter().filter(|p| p.kind == PhaseKind::Work) {
        for check in &phase.checks {
            out.extend(check_reading_concerns(&phase.id, check));
        }
    }
    out
}

/// The concerns about one check, up to one for each of the three kinds.
pub(crate) fn check_reading_concerns(phase: &PhaseId, check: &CheckSpec) -> Vec<String> {
    let found = read(&check.argv);
    let mut out = Vec::new();
    if let Some(variable) = found.unexpanded {
        out.push(format!(
            "phase `{phase}`: check `{}` gives git the text `{variable}`: no shell runs this check (its command is not a shell), so the variable is not \
             replaced and git is given the text itself, which is not a commit, and fails; write the check as a shell command (`bash -c '...'`, or as a \
             `CHECK:` line, which runs under bash) so that `{variable}` becomes the commit",
            check.name
        ));
    }
    if !found.uncommitted.is_empty() {
        let commands = found.uncommitted.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(" and ");
        out.push(format!(
            "phase `{phase}`: check `{}` runs {commands} with no commit named; after the engine's commit this shows nothing, so the check passes \
             whether or not the work was done: compare with `$NK_PHASE_BASE`, the commit the workspace was at when this phase started \
             (`git diff \"$NK_PHASE_BASE\" -- file`), or `$NK_BASE`, the commit the mission started from",
            check.name
        ));
    }
    if found.head_as_before {
        out.push(format!(
            "phase `{phase}`: check `{}` reads `HEAD` (`HEAD:file` or `git show HEAD`), but checks run after the work is committed, so `HEAD` is \
             the work itself and not the state before it; if it means the state before this phase's work, name `$NK_PHASE_BASE` \
             (`git show \"$NK_PHASE_BASE\":file`), or `$NK_BASE` for the state before the mission",
            check.name
        ));
    }
    if let Some(program) = found.process {
        out.push(format!(
            "phase `{phase}`: check `{}` runs `{program}` to look for a process, but what an attempt leaves running is ended with it and a worker \
             in the sandbox cannot list processes, so it cannot pass when the work was to leave something running: check what the work wrote \
             (a file and what is in it) instead",
            check.name
        ));
    }
    out
}

/// What the script of `argv` does that it cannot mean to. A check that is a shell (`bash -c script`,
/// `sh -c script`) is cut into the commands the shell will run, where `"$NK_BASE"` is a commit. Any
/// other argv is run directly, with no shell to expand anything: it is one command whose words are
/// given to the program as they are, so a `$NK_BASE` in it is the text itself and names nothing.
fn read(argv: &[String]) -> Findings {
    let (all, literal) = match shell_script(argv) {
        Some((script, _)) => (commands(script), false),
        None => (vec![argv.to_vec()], true),
    };
    let mut found = Findings::default();
    for words in all {
        let words = without_prefix(&words);
        let Some(first) = words.first().map(|w| basename(w)) else { continue };
        match first {
            "git" => read_git(&words[1..], literal, &mut found),
            "pgrep" => found.process = found.process.or(Some("pgrep")),
            "pkill" => found.process = found.process.or(Some("pkill")),
            "ps" => found.process = found.process.or(Some("ps")),
            "killall" => found.process = found.process.or(Some("killall")),
            _ => {}
        }
    }
    found
}

/// Reads one `git` command (`args` is what comes after `git`, `literal` is true for a direct argv).
/// Whether a base is named is judged for this command alone: an `echo "$NK_BASE"` before it, or a
/// `git show "$NK_BASE":f` after it, does not make this command's `HEAD` read a comparison.
fn read_git(args: &[String], literal: bool, found: &mut Findings) {
    let rest = after_global_options(args);
    let Some((subcommand, rest)) = rest.split_first() else { return };
    // Nothing replaces a variable in a direct argv: git is given the text, and fails on it. That is not
    // "an empty diff passes", so it is said on its own and the command is read no further.
    if literal && rest.iter().any(|w| w.contains("$NK_PHASE_BASE") || w.contains("$NK_BASE")) {
        let phase = rest.iter().any(|w| w.contains("$NK_PHASE_BASE"));
        found.unexpanded = found.unexpanded.or(Some(if phase { "$NK_PHASE_BASE" } else { "$NK_BASE" }));
        return;
    }
    let names_the_base = !literal && rest.iter().any(|w| w.contains("NK_BASE") || w.contains("NK_PHASE_BASE"));
    let mention = |found: &mut Findings, what: &'static str| {
        if !found.uncommitted.contains(&what) {
            found.uncommitted.push(what);
        }
    };
    match subcommand.as_str() {
        "status" => mention(found, "git status"),
        "diff" if !rest.iter().any(|w| w == "--no-index") && !names_a_commit(rest, literal) => mention(found, "git diff"),
        "show" if !names_the_base && revisions(rest, literal).contains(&"HEAD") => found.head_as_before = true,
        _ => {}
    }
    if !names_the_base && rest.iter().any(|w| w.contains("HEAD:")) {
        found.head_as_before = true;
    }
}

/// The arguments after git's own options (`-C dir`, `-c key=value`, `--no-pager`, `--git-dir=x`).
fn after_global_options(args: &[String]) -> &[String] {
    let mut at = 0;
    while let Some(word) = args.get(at) {
        match word.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => at += 2,
            w if w.starts_with('-') => at += 1,
            _ => break,
        }
    }
    args.get(at..).unwrap_or(&[])
}

/// The words of a `git diff` or `git show` that can name a revision: those before `--` that are
/// not options. In a direct argv (`literal`) a word with a `$` or a backtick in it is the text itself,
/// not something a shell will expand to a commit, so it is not a revision.
fn revisions(args: &[String], literal: bool) -> Vec<&str> {
    args.iter()
        .take_while(|w| *w != "--")
        .filter(|w| !w.starts_with('-'))
        .filter(|w| !(literal && (w.contains('$') || w.contains('`'))))
        .map(String::as_str)
        .collect()
}

/// True when a `git diff` names a commit other than the work itself.
fn names_a_commit(args: &[String], literal: bool) -> bool {
    revisions(args, literal).iter().any(|w| !matches!(*w, "HEAD" | "@"))
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The words of a command without what comes before the program: `if`, `then`, `!`, `{`, `env`,
/// `command`, `exec`, `time` and `VAR=value` assignments.
fn without_prefix(words: &[String]) -> &[String] {
    let mut at = 0;
    while let Some(word) = words.get(at) {
        let skipped = matches!(word.as_str(), "if" | "then" | "elif" | "else" | "do" | "while" | "until" | "!" | "{" | "env" | "command" | "exec" | "time")
            || is_assignment(word);
        if !skipped {
            break;
        }
        at += 1;
    }
    words.get(at..).unwrap_or(&[])
}

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !name.starts_with(|c: char| c.is_ascii_digit()),
        None => false,
    }
}

// ------------------------------------------------------------------ cutting a script

/// Where the reader is: in plain command text, in double quotes, or in backticks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Command,
    Double,
    Backtick,
}

/// The commands of a script, each as its words. Quoted text stays inside one word (single
/// quotes whole; double quotes whole except that a `$( )` or backticks inside them start
/// commands of their own, whose words are returned too).
fn commands(script: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut stack = vec![Place::Command];
    let mut chars = script.chars().peekable();
    let end_word = |word: &mut String, words: &mut Vec<String>| {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
    };
    let end_command = |word: &mut String, words: &mut Vec<String>, out: &mut Vec<Vec<String>>| {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
        if !words.is_empty() {
            out.push(std::mem::take(words));
        }
    };
    while let Some(c) = chars.next() {
        let place = stack.last().copied().unwrap_or(Place::Command);
        match (place, c) {
            (_, '\\') => {
                word.push(c);
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            (Place::Double, '"') => {
                stack.pop();
                word.push(c);
            }
            (Place::Double, '$') if chars.peek() == Some(&'(') => {
                chars.next();
                end_command(&mut word, &mut words, &mut out);
                stack.push(Place::Command);
            }
            (Place::Double, '`') | (Place::Command, '`') => {
                end_command(&mut word, &mut words, &mut out);
                stack.push(Place::Backtick);
            }
            (Place::Backtick, '`') => {
                end_command(&mut word, &mut words, &mut out);
                stack.pop();
            }
            (Place::Double, _) => word.push(c),
            (_, '\'') => {
                word.push(c);
                for inner in chars.by_ref() {
                    word.push(inner);
                    if inner == '\'' {
                        break;
                    }
                }
            }
            (_, '"') => {
                word.push(c);
                stack.push(Place::Double);
            }
            (_, '$') if chars.peek() == Some(&'(') => {
                chars.next();
                end_command(&mut word, &mut words, &mut out);
                stack.push(Place::Command);
            }
            (_, '(') => {
                end_command(&mut word, &mut words, &mut out);
                stack.push(Place::Command);
            }
            (_, ')') => {
                end_command(&mut word, &mut words, &mut out);
                if stack.len() > 1 && stack.last() == Some(&Place::Command) {
                    stack.pop();
                }
            }
            (_, ';' | '|' | '&' | '<' | '>' | '\n') => end_command(&mut word, &mut words, &mut out),
            (_, c) if c.is_whitespace() => end_word(&mut word, &mut words),
            (_, c) => word.push(c),
        }
    }
    end_command(&mut word, &mut words, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(script: &str) -> CheckSpec {
        CheckSpec { name: "c".into(), argv: vec!["bash".into(), "-o".into(), "pipefail".into(), "-c".into(), script.into()], timeout_secs: 60 }
    }

    fn old_sh(script: &str) -> CheckSpec {
        CheckSpec { name: "c".into(), argv: vec!["sh".into(), "-c".into(), script.into()], timeout_secs: 60 }
    }

    fn named(script: &str) -> Vec<String> {
        let (a, b) = (check_reading_concerns(&"p".into(), &bash(script)), check_reading_concerns(&"p".into(), &old_sh(script)));
        assert_eq!(a, b, "both shell forms are read the same way");
        a
    }

    // The four real lines of an earlier scratch proof.

    #[test]
    fn the_real_one_line_added_check_is_named_for_reading_git_diff_with_no_commit() {
        let found = named(r#"test "$(git diff --numstat -- README.md | cut -f1,2)" = "$(printf '1\t0')""#);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("phase `p`: check `c` runs `git diff` with no commit named"), "{found:?}");
        assert!(found[0].contains("$NK_BASE"), "{found:?}");
    }

    #[test]
    fn the_real_original_preserved_check_is_named_for_reading_head_as_the_state_before() {
        let found = named("diff <(git show HEAD:README.md) <(sed '$d' README.md)");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("reads `HEAD`") && found[0].contains("`HEAD` is the work itself"), "{found:?}");
    }

    #[test]
    fn the_real_script_untouched_check_is_named_because_it_can_never_fail() {
        let found = named("git diff --quiet -- make-line.sh");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("`git diff`") && found[0].contains("shows nothing"), "{found:?}");
    }

    #[test]
    fn the_real_sleep_running_check_is_named_because_it_can_never_pass() {
        let found = named("pgrep -f 'sleep 900' >/dev/null");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("`pgrep`") && found[0].contains("ended with it") && found[0].contains("cannot list processes"), "{found:?}");
    }

    // Their right forms.

    #[test]
    fn the_right_forms_of_the_four_lines_are_not_named() {
        for script in [
            r#"test "$(git diff --numstat "$NK_BASE" -- README.md | cut -f1,2)" = "$(printf '1\t0')""#,
            r#"diff <(git show "$NK_BASE":README.md) <(sed '$d' README.md)"#,
            r#"git diff --quiet "$NK_BASE" -- make-line.sh"#,
            "test \"$(grep -c . README.md)\" -eq 4",
            r#"git diff --quiet $NK_BASE HEAD -- make-line.sh"#,
        ] {
            assert_eq!(named(script), Vec::<String>::new(), "{script}");
        }
    }

    #[test]
    fn a_diff_between_two_named_commits_is_not_named() {
        for script in ["git diff a1b2c3d HEAD -- f", "git diff a1b2c3d..HEAD --stat", "git diff main...feature -- src", "git diff --no-index a.txt b.txt"] {
            assert_eq!(named(script), Vec::<String>::new(), "{script}");
        }
    }

    // What else is read.

    #[test]
    fn git_status_and_a_bare_head_diff_are_named_and_each_command_once() {
        assert_eq!(named("test -z \"$(git status --porcelain)\"").len(), 1);
        assert_eq!(named("git diff HEAD --quiet").len(), 1, "HEAD alone is the work itself");
        let both = named("git diff --quiet && git status --short && git diff --stat");
        assert_eq!(both.len(), 1, "{both:?}");
        assert!(both[0].contains("`git diff` and `git status`"), "{both:?}");
    }

    #[test]
    fn git_options_before_the_subcommand_are_skipped() {
        assert_eq!(named("git -C sub --no-pager diff --quiet").len(), 1);
        assert_eq!(named("git -c core.pager=cat diff --quiet \"$NK_BASE\"").len(), 0);
    }

    #[test]
    fn git_show_of_head_and_head_colon_are_named_and_the_base_clears_them() {
        assert_eq!(named("git show HEAD --stat | grep -q README.md").len(), 1);
        assert_eq!(named("git cat-file -p HEAD:README.md | wc -l").len(), 1);
        assert_eq!(named(r#"git diff "$NK_BASE" HEAD -- a"#).len(), 0, "one command that names the base and HEAD compares them");
        assert_eq!(named(r#"git show "$NK_PHASE_BASE":a | wc -l"#).len(), 0);
        assert_eq!(named("git log --oneline -1").len(), 0);
        assert_eq!(named("git ls-files --error-unmatch f").len(), 0);
    }

    #[test]
    fn each_process_command_is_named_and_only_when_run() {
        for script in ["pgrep -f server", "pkill -0 server", "ps aux | grep -q server", "killall -0 server", "if pgrep x; then exit 0; fi"] {
            assert_eq!(named(script).len(), 1, "{script}");
        }
        for script in ["grep -q 'pgrep' notes.md", "echo \"ps is a command\"", "test -s out.log", "cargo test -p parser"] {
            assert_eq!(named(script), Vec::<String>::new(), "{script}");
        }
    }

    #[test]
    fn a_command_inside_a_quoted_string_is_not_read() {
        // Known miss: one quoted word is not looked into. Documented at the top of the module.
        assert_eq!(named("grep -q 'git diff' notes.md"), Vec::<String>::new());
        assert_eq!(named("grep -q \"git status\" notes.md"), Vec::<String>::new());
    }

    #[test]
    fn a_plain_argv_check_is_read_too() {
        let argv = |words: &[&str]| CheckSpec { name: "c".into(), argv: words.iter().map(|w| w.to_string()).collect(), timeout_secs: 5 };
        assert_eq!(check_reading_concerns(&"p".into(), &argv(&["git", "diff", "--quiet"])).len(), 1);
        assert_eq!(check_reading_concerns(&"p".into(), &argv(&["pgrep", "-f", "x"])).len(), 1);
        assert_eq!(check_reading_concerns(&"p".into(), &argv(&["cargo", "test"])).len(), 0);
    }

    #[test]
    fn a_check_can_be_named_for_more_than_one_thing_and_the_mission_lists_work_phases_in_order() {
        use nk_core::PhaseSpec;
        let phase = |id: &str, kind: PhaseKind, script: &str| PhaseSpec {
            id: id.into(),
            kind,
            objective: "x".into(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![bash(script)],
            max_attempts: None,
            timeout_secs: None,
        };
        let spec = MissionSpec {
            title: "t".into(),
            repo: None,
            base: None,
            allow_unchecked: false,
            phases: vec![phase("one", PhaseKind::Work, "git diff --quiet && pgrep x"), phase("two", PhaseKind::Review, "git diff --quiet"), phase("three", PhaseKind::Work, "git status")],
        };
        let found = reading_concerns(&spec);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found[0].starts_with("phase `one`") && found[0].contains("`git diff`"));
        assert!(found[1].starts_with("phase `one`") && found[1].contains("`pgrep`"));
        assert!(found[2].starts_with("phase `three`"), "a review's checks are not read: {found:?}");
    }

    #[test]
    fn the_reader_keeps_quotes_whole_and_finds_commands_inside_substitutions() {
        let got = commands(r#"test "$(git diff --numstat -- f | cut -f1)" = "$(printf '1\t0')" && echo 'a | b'"#);
        let flat: Vec<String> = got.iter().map(|w| w.join(" ")).collect();
        assert!(flat.contains(&"git diff --numstat -- f".to_string()), "{flat:?}");
        assert!(flat.contains(&"cut -f1".to_string()), "{flat:?}");
        assert!(flat.contains(&"echo 'a | b'".to_string()), "{flat:?}");
    }
}

/// The same concerns reach a person through `nk plan` (`concerns`) and `nk adopt`
/// (`all_concerns`), and `nk check` prints [`reading_concerns`] alone.
#[cfg(test)]
mod where_a_person_sees_them {
    use super::*;
    use nk_core::PhaseSpec;

    fn mission(script: &str) -> MissionSpec {
        let phase = PhaseSpec {
            id: "edit".into(),
            kind: PhaseKind::Work,
            objective: "The README gains exactly one line and nothing else in it changes".into(),
            persona: None,
            skills: vec![],
            depends: vec![],
            runtime: None,
            tier: None,
            checks: vec![CheckSpec {
                name: "one-line-added".into(),
                argv: vec!["bash".into(), "-o".into(), "pipefail".into(), "-c".into(), script.into()],
                timeout_secs: 60,
            }],
            max_attempts: None,
            timeout_secs: None,
        };
        MissionSpec { title: "t".into(), repo: None, base: None, allow_unchecked: false, phases: vec![phase] }
    }

    const WRONG: &str = r#"test "$(git diff --numstat -- README.md | cut -f1,2)" = "$(printf '1\t0')""#;
    const RIGHT: &str = r#"test "$(git diff --numstat "$NK_BASE" -- README.md | cut -f1,2)" = "$(printf '1\t0')""#;

    #[test]
    fn nk_plan_and_nk_adopt_carry_the_concern_and_a_right_form_carries_none() {
        let wrong = mission(WRONG);
        let reading = reading_concerns(&wrong);
        assert_eq!(reading.len(), 1);
        assert!(crate::concerns::concerns(&wrong).contains(&reading[0]), "nk plan prints it");
        assert!(crate::adopt_concerns::all_concerns(&wrong).contains(&reading[0]), "nk adopt prints it");

        let right = mission(RIGHT);
        assert!(reading_concerns(&right).is_empty());
        assert!(!crate::concerns::concerns(&right).iter().any(|c| c.contains("no commit named")));
    }
}

/// The reader reads what will run.
#[cfg(test)]
mod what_will_run {
    use super::*;

    fn argv(words: &[&str]) -> CheckSpec {
        CheckSpec { name: "c".into(), argv: words.iter().map(|w| w.to_string()).collect(), timeout_secs: 5 }
    }

    fn bash(script: &str) -> CheckSpec {
        CheckSpec { name: "c".into(), argv: vec!["bash".into(), "-o".into(), "pipefail".into(), "-c".into(), script.into()], timeout_secs: 5 }
    }

    fn found(check: &CheckSpec) -> Vec<String> {
        check_reading_concerns(&"p".into(), check)
    }

    #[test]
    fn a_literal_variable_in_a_direct_argv_names_nothing_because_git_receives_the_text_itself() {
        assert_eq!(found(&argv(&["git", "diff", "$NK_BASE", "--", "f"])).len(), 1, "git is given the five characters $NK_BASE, not a commit");
        assert_eq!(found(&argv(&["git", "diff", "$NK_PHASE_BASE", "--", "f"])).len(), 1);
        assert_eq!(found(&argv(&["git", "diff", "a1b2c3d", "--", "f"])).len(), 0, "a real commit in a direct argv is named");
        assert_eq!(found(&argv(&["git", "diff", "a1b2c3d..HEAD"])).len(), 0);
    }

    #[test]
    fn the_same_variable_inside_a_shell_does_name_a_commit() {
        assert_eq!(found(&bash(r#"git diff "$NK_BASE" -- f"#)).len(), 0);
        assert_eq!(found(&bash(r#"git diff $NK_PHASE_BASE -- f"#)).len(), 0);
    }

    #[test]
    fn a_base_named_by_another_command_does_not_clear_a_head_read() {
        let echoed = found(&bash(r#"echo "$NK_BASE"; git show HEAD:f"#));
        assert_eq!(echoed.len(), 1, "{echoed:?}");
        assert!(echoed[0].contains("reads `HEAD`"), "{echoed:?}");
        assert_eq!(found(&bash(r#"printf '%s' "$NK_PHASE_BASE" > base.txt && git show HEAD:f | grep -q x"#)).len(), 1);
        // The command that reads HEAD is the one that has to name the base.
        assert_eq!(found(&bash(r#"diff <(git show "$NK_BASE":f) <(git show HEAD:f)"#)).len(), 1, "named although it compares the two: the second command alone reads HEAD");
        assert_eq!(found(&bash(r#"git diff "$NK_BASE" HEAD -- f"#)).len(), 0);
    }

    #[test]
    fn the_sentence_for_git_diff_and_git_status_says_what_is_true() {
        for script in ["git diff --quiet -- f", "test -z \"$(git status --porcelain)\""] {
            let said = found(&bash(script));
            assert_eq!(said.len(), 1, "{script}");
            assert!(
                said[0].contains("after the engine's commit this shows nothing, so the check passes whether or not the work was done"),
                "{said:?}"
            );
            assert!(said[0].contains("`$NK_PHASE_BASE`") && said[0].contains("`$NK_BASE`"), "{said:?}");
            assert!(!said[0].contains("cannot tell whether the work was done"), "the old wording said it cannot tell: {said:?}");
        }
    }

    #[test]
    fn the_sentence_for_head_names_both_bases() {
        let said = found(&bash("git show HEAD:f"));
        assert!(said[0].contains("`$NK_PHASE_BASE`") && said[0].contains("`$NK_BASE`"), "{said:?}");
    }
}

/// A check that is not a shell and names `$NK_BASE` gets a sentence of its own.
#[cfg(test)]
mod unexpanded_variable {
    use super::*;

    fn argv(words: &[&str]) -> CheckSpec {
        CheckSpec { name: "c".into(), argv: words.iter().map(|w| w.to_string()).collect(), timeout_secs: 5 }
    }

    fn found(words: &[&str]) -> Vec<String> {
        check_reading_concerns(&"p".into(), &argv(words))
    }

    #[test]
    fn a_direct_argv_that_names_a_base_variable_says_that_no_shell_replaces_it() {
        for words in [
            vec!["git", "diff", "$NK_BASE", "--", "f"],
            vec!["git", "diff", "--quiet", "$NK_PHASE_BASE", "--", "f"],
            vec!["git", "show", "$NK_PHASE_BASE:f"],
            vec!["git", "-C", "sub", "diff", "$NK_BASE"],
        ] {
            let said = found(&words);
            assert_eq!(said.len(), 1, "{words:?}: {said:?}");
            assert!(said[0].starts_with("phase `p`: check `c` gives git the text `$NK_"), "{said:?}");
            assert!(said[0].contains("no shell runs this check"), "{said:?}");
            assert!(said[0].contains("git is given the text itself"), "{said:?}");
            assert!(!said[0].contains("passes whether or not the work was done"), "git fails on it, it does not pass on an empty diff: {said:?}");
        }
    }

    #[test]
    fn the_sentence_names_the_variable_and_how_to_write_the_check_so_that_a_shell_runs_it() {
        let said = found(&["git", "diff", "$NK_PHASE_BASE", "--", "f"]);
        assert!(said[0].contains("`$NK_PHASE_BASE`") && said[0].contains("bash -c"), "{said:?}");
        let said = found(&["git", "diff", "$NK_BASE", "--", "f"]);
        assert!(said[0].contains("`$NK_BASE`"), "{said:?}");
    }

    #[test]
    fn the_same_words_inside_a_shell_or_with_a_real_commit_get_no_such_sentence() {
        let shell = CheckSpec { name: "c".into(), argv: vec!["bash".into(), "-c".into(), r#"git diff "$NK_BASE" -- f"#.into()], timeout_secs: 5 };
        assert!(check_reading_concerns(&"p".into(), &shell).is_empty());
        assert!(found(&["git", "diff", "a1b2c3d", "--", "f"]).is_empty());
        let plain = found(&["git", "diff", "--quiet", "--", "f"]);
        assert_eq!(plain.len(), 1, "a diff with no commit still says what it says");
        assert!(plain[0].contains("passes whether or not the work was done"), "{plain:?}");
    }
}
