//! Turning a check command written on a mission line into the `argv` the engine runs.
//!
//! Every check runs under the shell, always: `bash -o pipefail -c COMMAND`. The mission author
//! writes the command text and nothing is ever interpolated into it, so the shell adds no
//! injection risk, and one rule is easier to trust than two. It also means the commands people
//! naturally write work as written: `CI=1 npm test`, `test -d $HOME/x`, `ls dist/*.js`, `cmd &`.
//! `pipefail` makes a pipe fail when any command in it fails, so `cargo test | tail -5` cannot
//! pass while the tests fail.

/// Turns one command string into the argv to run it with: always
/// `["bash", "-o", "pipefail", "-c", command]`, with the command trimmed. An empty command is
/// an error. The text is not parsed here, so a syntax error in it shows up when the check runs.
pub(crate) fn command_to_argv(command: &str) -> Result<Vec<String>, String> {
    let command = command.trim();
    if command.is_empty() {
        return Err("the command is empty".to_string());
    }
    Ok(["bash", "-o", "pipefail", "-c", command].iter().map(|word| word.to_string()).collect())
}

/// The script inside a shell argv this module knows: the current
/// `["bash", "-o", "pipefail", "-c", script]` and the older `["sh", "-c", script]`.
fn shell_script(argv: &[String]) -> Option<&str> {
    match argv {
        [shell, o, pipefail, c, script] if shell == "bash" && o == "-o" && pipefail == "pipefail" && c == "-c" => {
            Some(script)
        }
        [shell, c, script] if shell == "sh" && c == "-c" => Some(script),
        _ => None,
    }
}

/// Writes an argv back as the command text of a check.
///
/// Either shell form is written as its script, so an argv that [`command_to_argv`] produced
/// comes back as exactly the same argv, and an old `sh -c` argv reads back as the current
/// `bash -o pipefail -c` one. Any other (hand-built) argv is written as its words, shell-quoted,
/// which reads back as a bash check running the same command; it does not read back as the same
/// argv. Only argvs produced by the parser round-trip exactly.
pub(crate) fn argv_to_command(argv: &[String]) -> String {
    match shell_script(argv) {
        Some(script) => script.to_string(),
        None => argv.iter().map(|word| quote_word(word)).collect::<Vec<_>>().join(" "),
    }
}

/// Quotes one word with single quotes unless it is made only of plainly safe characters.
fn quote_word(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c);
    if !word.is_empty() && word.chars().all(safe) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(command: &str) -> Vec<String> {
        command_to_argv(command).unwrap_or_else(|e| panic!("{command}: {e}"))
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn bash(script: &str) -> Vec<String> {
        strings(&["bash", "-o", "pipefail", "-c", script])
    }

    #[test]
    fn every_command_becomes_bash_with_pipefail_whatever_it_contains() {
        for command in ["cargo test", "cargo test | tail -5", "a && b", "a; b", "a > f", "echo $(date)", "echo `date`", "true"] {
            assert_eq!(argv(command), bash(command), "{command}");
        }
    }

    #[test]
    fn commands_people_naturally_write_get_a_shell() {
        // None of these work without a shell: the assignment, the expansion, the glob, the `&`.
        assert_eq!(argv("CI=1 npm test"), bash("CI=1 npm test"));
        assert_eq!(argv("test -d $HOME/x"), bash("test -d $HOME/x"));
        assert_eq!(argv("ls dist/*.js"), bash("ls dist/*.js"));
        assert_eq!(argv("server --port 80 &"), bash("server --port 80 &"));
    }

    #[test]
    fn the_command_is_trimmed_and_otherwise_left_exactly_as_written() {
        assert_eq!(argv("  grep -q 'a  b'   \"c\"  f \n"), bash("grep -q 'a  b'   \"c\"  f"));
    }

    #[test]
    fn an_empty_command_is_an_error() {
        assert!(command_to_argv("").is_err());
        assert!(command_to_argv("  \t\n").is_err());
    }

    #[test]
    fn a_parsed_argv_is_written_back_as_its_script_and_reads_back_identically() {
        for command in ["cargo test", "CI=1 npm test", "cargo test | tail -n 5", "grep -q 'it'\\''s' f"] {
            let parsed = argv(command);
            let text = argv_to_command(&parsed);
            assert_eq!(text, command);
            assert_eq!(argv(&text), parsed);
        }
    }

    #[test]
    fn an_old_sh_dash_c_argv_is_written_back_as_its_script_and_reads_back_as_bash() {
        let old = strings(&["sh", "-c", "cargo test | tail -n 5"]);
        assert_eq!(argv_to_command(&old), "cargo test | tail -n 5");
        assert_eq!(argv(&argv_to_command(&old)), bash("cargo test | tail -n 5"));
    }

    #[test]
    fn a_hand_built_argv_is_written_as_quoted_words_and_then_reads_back_stably() {
        // Nothing is run here: only text in and text out.
        let words = strings(&["echo", "it's", "a \"b\"", "", "tab\tsep", "two words", "$HOME", "*"]);
        let text = argv_to_command(&words);
        assert_eq!(text, "echo 'it'\\''s' 'a \"b\"' '' 'tab\tsep' 'two words' '$HOME' '*'");
        // It reads back as a bash check, not as the same argv ...
        let parsed = argv(&text);
        assert_eq!(parsed, bash(&text));
        // ... and from then on nothing moves.
        assert_eq!(argv_to_command(&parsed), text);
    }

    #[test]
    fn a_sh_dash_c_with_other_arguments_is_just_words() {
        let odd = strings(&["sh", "-c", "true", "extra"]);
        assert_eq!(argv_to_command(&odd), "sh -c true extra");
    }

    #[test]
    fn quoted_words_run_as_the_same_words() {
        // Runs `bash` itself (present wherever checks run): the quoting must hand the shell
        // back exactly the words it was written from, including ones the shell would expand.
        let words = strings(&["it's", "a \"b\"", "", "tab\tsep", "two words", "$HOME", "*", "back\\slash", "new\nline", "`date`"]);
        let script = format!("printf '%s\\0' {}", argv_to_command(&words));
        let argv = argv(&script);
        let out = std::process::Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let mut got: Vec<String> = out.stdout.split(|b| *b == 0).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
        assert_eq!(got.pop().as_deref(), Some(""), "output ends after the last NUL");
        assert_eq!(got, words);
    }
}
