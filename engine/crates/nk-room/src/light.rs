//! Which commands are light: a check whose command starts only programs that cannot use this Mac's memory takes no room.
//!
//! A command is read by a small scanner, not by a shell. It finds every place where a program starts and judges the program word
//! there. **When the scanner cannot tell what a command starts, the command is heavy**: a wrong "heavy" costs time, a wrong "light"
//! costs memory, so doubt goes to heavy.
//!
//! Where a program starts: the first word, and the first word after `&&`, `||`, `;`, `|`, a newline, `$(`, `<(`, `>(`, `(`, `{`, and
//! after the words `!`, `if`, `then`, `elif`, `else`, `do`, `while`, `until`. Words of the form `NAME=value` in front of a program are
//! skipped. `timeout` is seen through: it, its options and its duration are skipped and the next word is the program. Quoted text is not
//! looked into, with one exception: text inside double quotes is scanned for `$(`, because the shell runs it.
//!
//! Always heavy, whatever the list says: a program word that holds `$` or is a path (it holds `/`); the words `eval`, `exec`, `source`,
//! `.`, `sh`, `bash`, `zsh`, `env`, `xargs`, `nohup`, `time`, `command` and `sudo` as a program; a here-document (`<<`); a lone `&`
//! (background); an unclosed quote or `$(`; **any backtick** (bash cuts a backtick substitution out of the text before it reads it, so
//! the scanner would read it differently; `$(` does the same work); arithmetic (`$((`) and ANSI-C quoting (`$'`), which are not read; a
//! `(` where an argument is expected (a function definition `name() ...`, or an error); an assignment to `PATH`, `BASH_ENV`, `ENV` or a
//! `GIT_*` name (it changes which program runs); a command that starts no program at all.
//!
//! Some programs on the list start other programs, and they are light only without the words that make them do so: `git` only with one of `diff status log show ls-files grep rev-parse cat-file` as its first word that is not an option,
//! and with none of `-c`, `--config-env`, `-C`, `--exec-path`, `-x`, `--exec`, `--ext-diff`, `--textconv` among its words; `awk` with
//! no `system`, `getline` or `|` in its words (the quoted script too); `rg` without `--pre`; `sort` without `--compress-program`.

/// The programs that are light unless `light_programs` in `room.json` says otherwise.
pub const DEFAULT_LIGHT_PROGRAMS: [&str; 31] = [
    "grep", "egrep", "fgrep", "rg", "test", "[", "[[", "ls", "cat", "head", "tail", "wc", "diff", "cmp", "cut", "sort", "uniq", "tr", "sed", "awk", "echo", "printf",
    "true", "false", "stat", "git", "jq", "cp", "mkdir", "basename", "dirname",
];

/// Programs that are never light, whatever the list: they start other programs, or may be anything.
const ALWAYS_HEAVY: [&str; 13] = ["eval", "exec", "source", ".", "sh", "bash", "zsh", "env", "xargs", "nohup", "time", "command", "sudo"];

/// Words that begin a command list again: the next word is a program.
const OPENERS: [&str; 9] = ["!", "if", "then", "elif", "else", "do", "while", "until", "{"];

/// Words that close a construct: they start no program.
const CLOSERS: [&str; 4] = ["fi", "done", "esac", "}"];

/// The default list as owned texts.
pub fn default_light_programs() -> Vec<String> {
    DEFAULT_LIGHT_PROGRAMS.iter().map(|name| (*name).to_string()).collect()
}

/// Whether every program `command` starts is in `light` (and it starts at least one), by the rules in the module's words.
pub fn is_light(command: &str, light: &[String]) -> bool {
    let mut scanner = Scanner { text: command.chars().collect(), at: 0, light, programs: 0, collect: None };
    scanner.commands(Close::End).is_ok() && scanner.programs > 0
}

/// The words of `command` that are where a program starts (the program names, with their quotes taken off), in the order they are
/// read, judged by no list: for whoever needs to know which words of a command are programs and which are arguments (rule 3 of nk-remote, which leaves the program words out when it looks for the paths a check names that were not sent). A command the scanner cannot read to the end gives the words it found before the place it stopped.
pub fn program_words(command: &str) -> Vec<String> {
    let mut scanner = Scanner { text: command.chars().collect(), at: 0, light: &[], programs: 0, collect: Some(Vec::new()) };
    let _ = scanner.commands(Close::End);
    scanner.collect.unwrap_or_default()
}

/// What ends the list of commands being read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Close {
    /// The end of the text.
    End,
    /// A `)` (a subshell, `$(`, `<(`).
    Paren,
}

/// The program whose arguments are being read, for the programs that can start others by an argument.
struct Current {
    name: String,
    /// `git`: its subcommand (the first word that is not an option) was read.
    subcommand_read: bool,
}

/// `git` options that make it run something else (`-c alias.x=!cmd`, `-C dir`, `--exec-path`, `-x cmd` of a rebase, ...).
const GIT_HEAVY_OPTIONS: [&str; 8] = ["-c", "--config-env", "-C", "--exec-path", "-x", "--exec", "--ext-diff", "--textconv"];

/// The subcommands of `git` that only read.
const GIT_LIGHT_SUBCOMMANDS: [&str; 8] = ["diff", "status", "log", "show", "ls-files", "grep", "rev-parse", "cat-file"];

/// Whether `option` (as it is written) is `name` or `name=...`.
fn is_option(option: &str, name: &str) -> bool {
    option == name || option.strip_prefix(name).is_some_and(|rest| rest.starts_with('='))
}

impl Current {
    /// Reads one argument of the program: heavy when it is one of the words that make the program start another.
    fn argument(&mut self, word: &Word) -> Scan<()> {
        let text = word.text.as_str();
        match self.name.as_str() {
            "git" => {
                if GIT_HEAVY_OPTIONS.iter().any(|option| is_option(text, option)) {
                    return Err(Heavy);
                }
                if !self.subcommand_read && !text.starts_with('-') {
                    self.subcommand_read = true;
                    if !GIT_LIGHT_SUBCOMMANDS.contains(&text) {
                        return Err(Heavy);
                    }
                }
            }
            "awk" => {
                if text.contains("system") || text.contains("getline") || text.contains('|') {
                    return Err(Heavy);
                }
            }
            "rg" => {
                if is_option(text, "--pre") {
                    return Err(Heavy);
                }
            }
            "sort" => {
                // GNU sort takes an abbreviation of a long option that is not ambiguous (`--co`).
                let option = text.split('=').next().unwrap_or(text);
                if option.len() >= 4 && "--compress-program".starts_with(option) {
                    return Err(Heavy);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// What the next word is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// A program (the first word, or after an operator or an opener).
    Program,
    /// An argument.
    Argument,
    /// An option or the duration of `timeout`.
    TimeoutOption,
    /// The value of `timeout -s` or `-k`.
    TimeoutValue,
}

/// A word, with its quotes taken off.
struct Word {
    /// The word as written, for the look at `NAME=value`.
    raw: String,
    /// The word with quotes and escapes taken off (a substitution is left out).
    text: String,
    /// The word holds a `$` or a backtick anywhere, even in quotes: what it means is not known until the shell runs.
    dynamic: bool,
}

/// Heavy (the command is not light).
struct Heavy;

type Scan<T> = Result<T, Heavy>;

struct Scanner<'a> {
    text: Vec<char>,
    at: usize,
    light: &'a [String],
    /// How many programs were found, in the whole command.
    programs: usize,
    /// When it is set the scanner only collects the program words (see [`program_words`]) and judges nothing.
    collect: Option<Vec<String>>,
}

impl Scanner<'_> {
    fn peek(&self) -> Option<char> {
        self.text.get(self.at).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.text.get(self.at + offset).copied()
    }

    /// Reads a list of commands until `close`.
    fn commands(&mut self, close: Close) -> Scan<()> {
        let mut next = Next::Program;
        let mut redirect = false;
        let mut double_bracket = false;
        let mut current: Option<Current> = None;
        loop {
            let Some(ch) = self.peek() else {
                return if close == Close::End { Ok(()) } else { Err(Heavy) };
            };
            match ch {
                ' ' | '\t' | '\r' => self.at += 1,
                '\\' if self.peek_at(1) == Some('\n') => self.at += 2,
                '\n' => {
                    self.at += 1;
                    next = Next::Program;
                    redirect = false;
                }
                '#' => {
                    // A comment runs to the end of the line.
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                ';' => {
                    self.at += 1;
                    next = Next::Program;
                    redirect = false;
                }
                '|' => {
                    self.at += 1;
                    if matches!(self.peek(), Some('|' | '&')) {
                        self.at += 1;
                    }
                    if !double_bracket {
                        next = Next::Program;
                        redirect = false;
                    }
                }
                '&' => match self.peek_at(1) {
                    Some('&') => {
                        self.at += 2;
                        if !double_bracket {
                            next = Next::Program;
                            redirect = false;
                        }
                    }
                    Some('>') => {
                        // `&>file` and `&>>file` write to a file.
                        self.at += 2;
                        if self.peek() == Some('>') {
                            self.at += 1;
                        }
                        redirect = true;
                    }
                    _ => return Err(Heavy),
                },
                '(' => {
                    self.at += 1;
                    if !double_bracket {
                        // A `(` where an argument is expected is a function definition (`name() ...`) or an error.
                        if next == Next::Argument {
                            return Err(Heavy);
                        }
                        self.commands(Close::Paren)?;
                        next = Next::Argument;
                        current = None;
                        redirect = false;
                    }
                }
                ')' => {
                    if close == Close::Paren {
                        self.at += 1;
                        return Ok(());
                    }
                    if double_bracket {
                        self.at += 1;
                    } else {
                        return Err(Heavy);
                    }
                }
                '<' | '>' => {
                    if ch == '<' && self.peek_at(1) == Some('<') {
                        // A here-document (or a here-string): not read.
                        return Err(Heavy);
                    }
                    self.at += 1;
                    if self.peek() == Some('(') {
                        // `<(cmd)` and `>(cmd)` run `cmd`, also inside `[[ ]]`.
                        self.at += 1;
                        self.commands(Close::Paren)?;
                        continue;
                    }
                    if double_bracket {
                        continue;
                    }
                    if matches!(self.peek(), Some('>' | '&' | '|')) || (ch == '<' && self.peek() == Some('>')) {
                        self.at += 1;
                    }
                    redirect = true;
                }
                _ => {
                    let word = self.word()?;
                    // A number right before `<` or `>` is the file number of a redirection (`2>&1`), not a word.
                    if !word.text.is_empty() && word.text.chars().all(|c| c.is_ascii_digit()) && matches!(self.peek(), Some('<' | '>')) {
                        continue;
                    }
                    if redirect {
                        redirect = false;
                        continue;
                    }
                    next = self.judge(word, next, &mut double_bracket, &mut current)?;
                }
            }
        }
    }

    /// What follows a word that was read where `next` said.
    fn judge(&mut self, word: Word, next: Next, double_bracket: &mut bool, current: &mut Option<Current>) -> Scan<Next> {
        match next {
            Next::TimeoutValue => Ok(Next::TimeoutOption),
            Next::TimeoutOption => {
                if word.text == "-s" || word.text == "-k" {
                    Ok(Next::TimeoutValue)
                } else if word.text.starts_with('-') && word.text.len() > 1 {
                    Ok(Next::TimeoutOption)
                } else {
                    // The duration; the program comes next.
                    Ok(Next::Program)
                }
            }
            Next::Argument => {
                if *double_bracket && word.text == "]]" {
                    *double_bracket = false;
                }
                if let Some(program) = current.as_mut() {
                    program.argument(&word)?;
                }
                Ok(Next::Argument)
            }
            Next::Program if self.collect.is_some() => {
                if is_assignment(&word.raw) {
                    return Ok(Next::Program);
                }
                let name = word.text.as_str();
                if OPENERS.contains(&name) {
                    return Ok(Next::Program);
                }
                if CLOSERS.contains(&name) {
                    return Ok(Next::Argument);
                }
                if let Some(found) = self.collect.as_mut() {
                    found.push(name.to_string());
                }
                if name == "timeout" {
                    return Ok(Next::TimeoutOption);
                }
                if name == "[[" {
                    *double_bracket = true;
                }
                Ok(Next::Argument)
            }
            Next::Program => {
                if is_assignment(&word.raw) {
                    // `PATH=bin grep x f` runs `bin/grep`; `GIT_*` can name a program git runs.
                    if changes_what_runs(&word.raw) {
                        return Err(Heavy);
                    }
                    return Ok(Next::Program);
                }
                if word.dynamic || word.text.contains('/') {
                    return Err(Heavy);
                }
                let name = word.text.as_str();
                if OPENERS.contains(&name) {
                    return Ok(Next::Program);
                }
                if CLOSERS.contains(&name) {
                    *current = None;
                    return Ok(Next::Argument);
                }
                if ALWAYS_HEAVY.contains(&name) {
                    return Err(Heavy);
                }
                if name == "timeout" {
                    return Ok(Next::TimeoutOption);
                }
                if self.light.iter().any(|program| program == name) {
                    self.programs += 1;
                    *current = Some(Current { name: name.to_string(), subcommand_read: false });
                    if name == "[[" {
                        *double_bracket = true;
                    }
                    return Ok(Next::Argument);
                }
                Err(Heavy)
            }
        }
    }

    /// Reads one word: quotes and escapes taken off, and every command it runs (`$(...)`) read as commands. A backtick is heavy.
    fn word(&mut self) -> Scan<Word> {
        let start = self.at;
        let (mut text, mut dynamic) = (String::new(), false);
        while let Some(ch) = self.peek() {
            match ch {
                ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' => break,
                '\\' => {
                    self.at += 1;
                    match self.peek() {
                        Some('\n') => self.at += 1,
                        Some(escaped) => {
                            text.push(escaped);
                            self.at += 1;
                        }
                        None => {}
                    }
                }
                '\'' => {
                    self.at += 1;
                    loop {
                        match self.peek() {
                            None => return Err(Heavy),
                            Some('\'') => {
                                self.at += 1;
                                break;
                            }
                            Some(inside) => {
                                dynamic |= inside == '$' || inside == '`';
                                text.push(inside);
                                self.at += 1;
                            }
                        }
                    }
                }
                '"' => {
                    self.at += 1;
                    self.double_quoted(&mut text, &mut dynamic)?;
                }
                '`' => return Err(Heavy),
                '$' => {
                    dynamic = true;
                    self.dollar(&mut text)?;
                }
                other => {
                    text.push(other);
                    self.at += 1;
                }
            }
        }
        Ok(Word { raw: self.text[start..self.at].iter().collect(), text, dynamic })
    }

    /// After a `$` that is not in double quotes: `$(` reads a command, `$((` and `$'` are not read, anything else is text.
    fn dollar(&mut self, text: &mut String) -> Scan<()> {
        match self.peek_at(1) {
            Some('(') => {
                if self.peek_at(2) == Some('(') {
                    return Err(Heavy);
                }
                self.at += 2;
                self.commands(Close::Paren)
            }
            Some('\'') => Err(Heavy),
            _ => {
                text.push('$');
                self.at += 1;
                Ok(())
            }
        }
    }

    /// Inside double quotes, after the opening one: `$(` and backticks run commands, a backslash escapes, the closing quote ends it.
    fn double_quoted(&mut self, text: &mut String, dynamic: &mut bool) -> Scan<()> {
        loop {
            let Some(ch) = self.peek() else { return Err(Heavy) };
            match ch {
                '"' => {
                    self.at += 1;
                    return Ok(());
                }
                '\\' => {
                    self.at += 1;
                    if let Some(escaped) = self.peek() {
                        if escaped != '\n' {
                            text.push(escaped);
                        }
                        self.at += 1;
                    }
                }
                '`' => return Err(Heavy),
                '$' => {
                    *dynamic = true;
                    if self.peek_at(1) == Some('(') {
                        if self.peek_at(2) == Some('(') {
                            return Err(Heavy);
                        }
                        self.at += 2;
                        self.commands(Close::Paren)?;
                    } else {
                        text.push('$');
                        self.at += 1;
                    }
                }
                other => {
                    text.push(other);
                    self.at += 1;
                }
            }
        }
    }
}

/// Whether the assignment `raw` (`NAME=value`) is to a variable that changes which program runs: `PATH`, `BASH_ENV`, `ENV`, `GIT_*`.
fn changes_what_runs(raw: &str) -> bool {
    let name = raw.split_once('=').map_or(raw, |(name, _)| name);
    let name = name.strip_suffix('+').unwrap_or(name);
    matches!(name, "PATH" | "BASH_ENV" | "ENV") || name.starts_with("GIT_")
}

/// Whether a word as written is `NAME=value` (or `NAME+=value`) with an unquoted name.
fn is_assignment(raw: &str) -> bool {
    let Some((name, _)) = raw.split_once('=') else { return false };
    let name = name.strip_suffix('+').unwrap_or(name);
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_says(command: &str) -> bool {
        is_light(command, &default_light_programs())
    }

    /// Rule 1's own examples, light.
    #[test]
    fn the_examples_of_rule_1_that_are_light_are_light() {
        for command in [
            "grep -q 'fn b43_' crates/a/src/x.rs",
            "test \"$(grep -c 'x' f)\" -ge 3",
            "! grep -rq TODO src && test -f out/a.txt",
            "[ -s docs/a.md ]",
            "A=1 grep x f | wc -l",
            "git diff --stat $NK_BASE | grep -q src/",
            "cp a b && cmp a b",
            "timeout 5 grep x f",
        ] {
            assert!(default_says(command), "should be light: {command}");
        }
    }

    /// Rule 1's own examples, heavy.
    #[test]
    fn the_examples_of_rule_1_that_are_heavy_are_heavy() {
        for command in [
            "cargo test",
            "timeout 540 cargo test -p x",
            "DEMO_REQUIRE_ROADS=1 timeout 540 cargo test -p demo-core b38_",
            "./scripts/check.sh",
            "sh -c 'grep x f'",
            "bash scripts/a.sh",
            "python3 tools/x.py",
            "grep x f | xargs rm",
            "make",
            "xcodebuild -scheme A build",
            "env X=1 grep x f",
            "$CMD x",
            "grep x f && cargo build",
            "test \"$(cargo metadata | wc -l)\" -gt 3",
            "grep 'x",
        ] {
            assert!(!default_says(command), "should be heavy: {command}");
        }
    }

    #[test]
    fn every_always_heavy_word_is_heavy_even_when_the_list_names_it() {
        let everything: Vec<String> = ALWAYS_HEAVY.iter().map(|s| (*s).to_string()).chain(DEFAULT_LIGHT_PROGRAMS.iter().map(|s| (*s).to_string())).collect();
        for word in ALWAYS_HEAVY {
            assert!(!is_light(&format!("{word} x"), &everything), "{word} is always heavy");
            assert!(!is_light(&format!("grep x f && {word} y"), &everything), "{word} after an operator is always heavy");
        }
        assert!(!is_light("grep x f &", &everything), "a lone & is a background job");
        assert!(!is_light("cat <<EOF\nx\nEOF", &everything), "a here-document is not read");
        assert!(!is_light("cat <<< x", &everything), "a here-string is not read either");
        assert!(!is_light("grep \"x", &everything), "an unclosed double quote");
        assert!(!is_light("echo $(grep x f", &everything), "an unclosed $(");
        assert!(!is_light("echo `grep x f", &everything), "an unclosed backtick");
        assert!(!is_light("echo $((1 + 1))", &everything), "arithmetic is not read");
        assert!(!is_light("echo $'a\\'b'", &everything), "ANSI-C quoting is not read");
        assert!(!is_light("grep x f )", &everything), "a stray )");
        assert!(!is_light("", &everything) && !is_light("   ", &everything) && !is_light("A=1", &everything), "no program at all is not light");
    }

    #[test]
    fn a_program_is_found_after_each_operator_opener_and_substitution() {
        for command in [
            "grep x f ; cargo build",
            "grep x f && cargo build",
            "grep x f || cargo build",
            "grep x f | cargo build",
            "grep x f |& cargo build",
            "grep x f\ncargo build",
            "(cargo build)",
            "{ cargo build; }",
            "echo $(cargo build)",
            "echo `cargo build`",
            "echo \"$(cargo build)\"",
            "echo \"`cargo build`\"",
            "if cargo build; then echo ok; fi",
            "if grep x f; then cargo build; fi",
            "grep x f && while cargo build; do echo a; done",
            "until cargo build; do echo a; done",
            "if true; then echo a; elif cargo build; then echo b; fi",
            "if true; then echo a; else cargo build; fi",
            "! cargo build",
            "cat <(cargo build)",
            "echo x > >(cargo build)",
            "A=$(cargo build) grep x f",
            "echo x > $(cargo build)",
            "echo \"${x:-$(cargo build)}\"",
        ] {
            assert!(!default_says(command), "a heavy program hides here: {command}");
        }
        // And the light forms of the same shapes stay light.
        for command in [
            "grep x f ; echo a",
            "(grep x f)",
            "{ grep x f; }",
            "echo $(grep x f)",

            "if grep x f; then echo ok; else echo no; fi",
            "if grep x f; then echo ok; elif grep y f; then echo no; fi",
            "while grep x f; do echo a; done",
            "cat <(grep x f)",
            "grep x f > out.txt 2>&1",
            "grep x f 2>/dev/null | wc -l",
            "grep x f &> out.txt",
            "A=1 B=2 grep x f",
            "grep x f # a note, with an 'unclosed quote",
            "grep x f \\\n  | wc -l",
        ] {
            assert!(default_says(command), "should be light: {command:?}");
        }
    }

    #[test]
    fn quoted_text_is_not_looked_into_but_double_quotes_are_scanned_for_what_the_shell_runs() {
        assert!(default_says("grep 'cargo build' f"), "single quotes hide everything");
        assert!(default_says("grep \"cargo build\" f"), "double quotes hide words");
        assert!(default_says("echo 'a; cargo build; b'"));
        assert!(default_says("echo \"a && cargo build\""));
        assert!(!default_says("echo \"$(cargo build)\""), "the shell runs $( inside double quotes");
        assert!(default_says("echo '$(cargo build)'"), "but not inside single quotes");
        assert!(default_says("echo \"\\$(cargo build)\""), "an escaped $ runs nothing");
        assert!(!default_says("'cargo' build"), "a quoted program name is still the program");
        assert!(default_says("'grep' x f"), "and a quoted light program is light");
        assert!(!default_says("'$CMD' x"), "a program word that holds a $ even in quotes is heavy");
    }

    #[test]
    fn timeout_is_seen_through_with_its_options_and_duration() {
        assert!(default_says("timeout 5 grep x f"));
        assert!(default_says("timeout -s KILL 5 grep x f"));
        assert!(default_says("timeout -k 2 5 grep x f"));
        assert!(default_says("timeout --signal=KILL --foreground 5 grep x f"));
        assert!(default_says("A=1 timeout 5 grep x f | wc -l"));
        assert!(!default_says("timeout -s KILL 5 cargo test"));
        assert!(!default_says("timeout 5"), "a timeout with no program starts none");
        assert!(!default_says("timeout 5 bash x"));
        assert!(!default_says("timeout 5 timeout 5 env x"));
        assert!(!default_says("timeout 5 ./x"));
    }

    #[test]
    fn a_path_or_a_dollar_in_the_program_word_is_heavy_and_so_is_a_word_that_is_not_in_the_list() {
        assert!(!default_says("/bin/grep x f"));
        assert!(!default_says("./grep x f"));
        assert!(!default_says("scripts/grep x f"));
        assert!(!default_says("$GREP x f"));
        assert!(!default_says("${GREP} x f"));
        assert!(!default_says("$(echo grep) x f"));
        assert!(!default_says("`echo grep` x f"));
        assert!(!default_says("gre* x f"));
        assert!(!default_says("{grep,cargo} x f"));
        assert!(!default_says("for f in a b; do grep x $f; done"), "`for` is a program word that is not in the list");
        assert!(!default_says("case x in x) grep x f;; esac"));
        assert!(!default_says("f() { grep x f; }; f"));
    }

    #[test]
    fn a_double_bracket_test_is_one_light_command_with_its_own_operators() {
        assert!(default_says("[[ -s docs/a.md ]]"));
        assert!(default_says("[[ -f a && -f b ]]"));
        assert!(default_says("[[ -f a || ( -f b && -f c ) ]]"));
        assert!(default_says("[[ -f a ]] && echo ok"));
        assert!(!default_says("[[ -f a ]] && cargo build"));
        assert!(default_says("[ -f a -a -f b ]"));
        assert!(default_says("[[ $(grep -c x f) -gt 2 ]]"));
        assert!(!default_says("[[ $(cargo metadata | wc -l) -gt 2 ]]"));
    }

    #[test]
    fn a_list_replaces_the_default_and_an_empty_list_makes_nothing_light() {
        let only: Vec<String> = vec!["grep".into()];
        assert!(is_light("grep x f", &only));
        assert!(!is_light("wc -l f", &only), "wc is not in this list");
        assert!(!is_light("grep x f | wc -l", &only));
        let more: Vec<String> = vec!["make".into()];
        assert!(is_light("make", &more), "a program the person added");
        assert!(!is_light("grep x f", &more), "and the default is gone");
        assert!(!is_light("grep x f", &[]), "an empty list: no check is light");
        assert!(!is_light("timeout 5 grep x f", &[]));
    }

    #[test]
    fn the_default_list_is_the_one_the_brief_names() {
        let names: Vec<&str> = DEFAULT_LIGHT_PROGRAMS.to_vec();
        for name in ["grep", "egrep", "fgrep", "rg", "test", "[", "[[", "ls", "cat", "head", "tail", "wc", "diff", "cmp", "cut", "sort", "uniq", "tr", "sed", "awk", "echo", "printf", "true", "false", "stat", "git", "jq", "cp", "mkdir", "basename", "dirname"] {
            assert!(names.contains(&name), "{name}");
        }
        assert_eq!(names.len(), 31);
    }

    /// B2 of the review: a `(` where an argument is expected is a function definition, however the function is named.
    #[test]
    fn a_function_named_after_a_light_program_is_heavy() {
        for command in [
            "grep() { cargo build; }; grep x f",
            "grep() if cargo build; then true; fi; grep",
            "echo() { cargo build; }; echo",
            "grep x f && cat() { cargo build; }",
            "grep x (f)",
        ] {
            assert!(!default_says(command), "a function definition is heavy: {command}");
        }
        assert!(default_says("(grep x f) && (cat f)"), "a subshell where a program starts is still read");
        assert!(default_says("cat <(grep x f) <(wc -l f)"), "and so is a process substitution");
    }

    /// B3 of the review: bash runs a process substitution inside `[[ ]]` too.
    #[test]
    fn a_process_substitution_inside_a_double_bracket_is_read() {
        for command in ["[[ -e <(cargo build) ]]", "[[ -n >(cargo build) ]]", "[[ -f a && -e <(cargo build) ]]", "[[ -e <( cargo build ) ]] && echo ok"] {
            assert!(!default_says(command), "{command}");
        }
        assert!(default_says("[[ -e <(grep x f) ]]"));
        assert!(default_says("[[ -n >(wc -l) ]]"));
        assert!(default_says("[[ a < b ]]"), "a string comparison is not a substitution");
    }

    /// B4 of the review: a backtick is heavy wherever it is, because bash cuts it out of the text before it reads it.
    #[test]
    fn any_backtick_is_heavy() {
        for command in [
            "echo `echo \\`cargo build\\``",
            "echo `true '`; cargo build; echo '`'",
            "echo `grep x f`",
            "echo \"`grep x f`\"",
            "grep x f && echo `date`",
            "A=`grep x f` grep x f",
            "echo a`grep x f`b",
        ] {
            assert!(!default_says(command), "{command}");
        }
        assert!(default_says("echo '`'"), "a backtick in single quotes is only text");
        assert!(default_says("echo \\`"), "an escaped backtick is only text");
        assert!(default_says("echo \"\\`\""), "so is one escaped in double quotes");
        assert!(default_says("echo $(grep x f)"), "$( is still read");
    }

    /// W1: programs on the list that start other programs.
    #[test]
    fn a_light_program_that_starts_another_by_its_arguments_is_heavy() {
        for command in [
            "git bisect run cargo test",
            "git submodule foreach cargo build",
            "git rebase -x 'cargo test' HEAD~1",
            "git -c alias.t='!cargo test' t",
            "git -c diff.external=./x.sh diff",
            "git --config-env=a=B diff",
            "git -C other diff",
            "git --exec-path=x diff",
            "git diff --ext-diff",
            "git diff --textconv",
            "git gc",
            "git fsck",
            "git clone x y",
            "git $X",
            "awk 'BEGIN{system(\"cargo build\")}'",
            "awk '{print | \"cmd\"}' f",
            "awk '{\"cmd\" | getline x}' f",
            "awk 'BEGIN { getline < \"f\" }'",
            "rg --pre cargo x",
            "rg --pre=cargo x",
            "sort --compress-program=cargo f",
            "sort --compress-program cargo f",
            "sort --co=cargo f",
            "git diff | awk '{system($0)}'",
        ] {
            assert!(!default_says(command), "{command}");
        }
        for command in [
            "git diff --stat $NK_BASE",
            "git status --short",
            "git log --oneline -n 3",
            "git show HEAD:README.md",
            "git ls-files | wc -l",
            "git grep -n x -- src",
            "git rev-parse HEAD",
            "git cat-file -p HEAD",
            "git --no-pager diff",
            "git",
            "awk '{print $1}' f",
            "awk -F, '{s += $2} END {print s}' f",
            "rg -n pattern src",
            "rg --pre-glob=x y",
            "sort -u f",
            "sort -k2 --reverse f",
            "sed -n '1,3p' f",
        ] {
            assert!(default_says(command), "{command}");
        }
        // A rule is for its program only: another program with the same words is not touched.
        assert!(default_says("grep -c system f"), "grep may name `system`");
        assert!(default_says("echo -c x"), "echo may have -c");
    }

    /// W4 of the review (rule 3 asks which words are programs): the words where a program starts, whatever the program is.
    #[test]
    fn the_words_where_a_program_starts_are_told() {
        assert_eq!(program_words("cargo build"), ["cargo"]);
        assert_eq!(program_words("A=1 timeout 5 cargo test -p x && echo done | wc -l"), ["timeout", "cargo", "echo", "wc"]);
        assert_eq!(program_words("test \"$(wc -c < crates/a/out/x)\" -gt 0"), ["test", "wc"]);
        assert_eq!(program_words("if grep -q x f; then cargo build; fi"), ["grep", "cargo"]);
        assert_eq!(program_words("[[ -f a && -f b ]] && npm run build"), ["[[", "npm"]);
        assert_eq!(program_words("./scripts/check.sh out"), ["./scripts/check.sh"]);
        assert_eq!(program_words("cargo build `x`"), ["cargo"], "a command it cannot read to the end gives what it found");
        assert!(program_words("").is_empty());
    }

    /// W2: an assignment that changes which program runs.
    #[test]
    fn an_assignment_to_a_variable_that_changes_which_program_runs_is_heavy() {
        for command in [
            "PATH=bin grep x f",
            "PATH=bin:$PATH; grep x f",
            "PATH+=:bin grep x f",
            "BASH_ENV=./x grep x f",
            "ENV=./x grep x f",
            "GIT_EXTERNAL_DIFF=./x git diff",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.t GIT_CONFIG_VALUE_0='!cargo build' git t",
            "A=1 GIT_DIR=x git status",
            "GIT_DIR=x",
        ] {
            assert!(!default_says(command), "{command}");
        }
        assert!(default_says("A=1 B=2 grep x f"));
        assert!(default_says("PATHS=x grep x f"), "only the names themselves");
        assert!(default_says("NK_BASE=x grep x f"));
        assert!(default_says("echo PATH=x"), "an argument is not an assignment");
    }
}
