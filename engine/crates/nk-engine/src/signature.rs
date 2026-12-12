//! A short signature of what a failing check printed, so two failures can be compared.
//!
//! A check that failed before any work and fails again after an attempt with the same signature
//! failed for a reason the work did not touch (a test that needs hardware the workspace lacks,
//! say). The signature is the names of the failing tests when the output has the usual shapes
//! (`test x ... FAILED`, `--- FAIL: X`, `FAILED tests/x.py::y`, `FAIL: test_x (m.C)`), else the
//! last lines of output with numbers, durations, hashes and temporary paths blanked.

use std::collections::BTreeSet;

/// How many of the last lines make up the signature when no test names are found.
const TAIL_LINES: usize = 20;
/// The longest a signature is shown to a person.
const SHOWN_CHARS: usize = 800;

/// The signature of a failing check's output. Empty when the output says nothing a comparison
/// could use: two empty signatures are never "the same failure", because a check that prints
/// nothing (`grep -q …`) gives no evidence of why it failed.
pub(crate) fn failure_signature(output: &str) -> String {
    let names = failing_names(output);
    if !names.is_empty() {
        let list: Vec<&str> = names.iter().map(String::as_str).collect();
        return format!("failing: {}", list.join(", "));
    }
    let lines: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let from = lines.len().saturating_sub(TAIL_LINES);
    let blanked: Vec<String> = lines[from..].iter().map(|l| blank_line(l)).collect();
    blanked.join("\n")
}

/// The signature cut for showing to a person.
pub(crate) fn shown(signature: &str) -> String {
    match signature.char_indices().nth(SHOWN_CHARS) {
        Some((end, _)) => format!("{}…", &signature[..end]),
        None => signature.to_string(),
    }
}

/// The names of the tests the output says failed, in any of the usual shapes.
fn failing_names(output: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut in_list = false;
    for raw in output.lines() {
        let line = raw.trim();
        // Rust: `test a::b ... FAILED`.
        if let Some(rest) = line.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... FAILED")
        {
            insert(&mut names, name);
        }
        // Rust: `---- a::b stdout ----`.
        if let Some(rest) = line.strip_prefix("---- ")
            && let Some(name) = rest.strip_suffix(" stdout ----")
        {
            insert(&mut names, name);
        }
        // Rust: the closing `failures:` list, one indented name per line.
        if line == "failures:" {
            in_list = true;
            continue;
        }
        if in_list {
            let indented = raw.starts_with("    ") || raw.starts_with('\t');
            if indented && !line.is_empty() && !line.contains(char::is_whitespace) {
                insert(&mut names, line);
                continue;
            }
            in_list = false;
        }
        // Go: `--- FAIL: TestName (0.00s)`, nested ones indented.
        if let Some(rest) = line.strip_prefix("--- FAIL: ")
            && let Some(name) = rest.split_whitespace().next()
        {
            insert(&mut names, name);
        }
        // pytest: `FAILED tests/test_x.py::test_y - AssertionError`.
        if let Some(rest) = line.strip_prefix("FAILED ")
            && let Some(name) = rest.split_whitespace().next()
            && (name.contains("::") || name.contains('/') || name.contains(".py"))
        {
            insert(&mut names, name);
        }
        // unittest: `FAIL: test_x (module.Class)` and `ERROR: test_x (module.Class)`.
        for prefix in ["FAIL: ", "ERROR: "] {
            if let Some(rest) = line.strip_prefix(prefix)
                && !rest.is_empty()
            {
                insert(&mut names, rest);
            }
        }
    }
    names
}

fn insert(names: &mut BTreeSet<String>, name: &str) {
    let name = name.trim();
    if !name.is_empty() {
        names.insert(name.to_string());
    }
}

/// One line with the things that change between runs blanked: temporary paths, long hex ids and
/// every run of digits (counts, durations, process ids, line numbers).
fn blank_line(line: &str) -> String {
    let words: Vec<String> = line
        .split_whitespace()
        .map(|word| if is_temp_path(word) { "<tmp>".to_string() } else { blank_digits(&blank_hex(word)) })
        .collect();
    words.join(" ")
}

/// Whether a word names something in a temporary folder.
fn is_temp_path(word: &str) -> bool {
    const MARKS: [&str; 5] = ["/tmp/", "/var/folders/", "/private/var/", "/private/tmp/", "/.tmp"];
    MARKS.iter().any(|m| word.contains(m))
}

/// Replaces each run of hex digits at least eight long that has a digit in it (a hash, a build
/// id) with `<hex>`.
fn blank_hex(word: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.len() >= 8 && run.chars().any(|c| c.is_ascii_digit()) {
            out.push_str("<hex>");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in word.chars() {
        if c.is_ascii_hexdigit() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// Replaces each run of ASCII digits with `#`.
fn blank_digits(word: &str) -> String {
    let mut out = String::new();
    let mut in_digits = false;
    for c in word.chars() {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('#');
            }
            in_digits = true;
        } else {
            in_digits = false;
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUST_FAILING: &str = "running 3 tests\n\
test b_two ... FAILED\n\
test a_one ... FAILED\n\
test fine ... ok\n\
\n\
failures:\n\
\n\
---- b_two stdout ----\n\
\n\
thread 'b_two' (43652454) panicked at crates/x/tests/audio.rs:275:9:\n\
the listener is not built\n\
\n\
failures:\n    a_one\n    b_two\n\
\n\
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 11.72s\n";

    #[test]
    fn rust_output_gives_the_sorted_names_of_the_failing_tests() {
        assert_eq!(failure_signature(RUST_FAILING), "failing: a_one, b_two");
    }

    #[test]
    fn rust_output_with_other_threads_durations_and_order_has_the_same_signature() {
        let again = RUST_FAILING
            .replace("43652454", "43668465")
            .replace("11.72s", "12.74s")
            .replace("test b_two ... FAILED\ntest a_one ... FAILED", "test a_one ... FAILED\ntest b_two ... FAILED");
        assert_eq!(failure_signature(&again), failure_signature(RUST_FAILING));
    }

    #[test]
    fn rust_output_with_a_different_failing_test_has_a_different_signature() {
        let other = RUST_FAILING.replace("a_one", "c_three");
        assert_ne!(failure_signature(&other), failure_signature(RUST_FAILING));
    }

    #[test]
    fn a_failures_list_alone_is_enough_when_the_output_was_cut_from_the_front() {
        let cut = "failures:\n    audio::one\n    audio::two\n\ntest result: FAILED. 1 passed; 2 failed; finished in 9.9s\n";
        assert_eq!(failure_signature(cut), "failing: audio::one, audio::two");
    }

    #[test]
    fn go_output_gives_the_failing_test_and_subtest_names() {
        let out = "=== RUN   TestA\n--- FAIL: TestA (0.00s)\n    --- FAIL: TestA/sub (0.00s)\n        a_test.go:12: boom\nFAIL\nFAIL\texample.com/p\t0.014s\n";
        assert_eq!(failure_signature(out), "failing: TestA, TestA/sub");
    }

    #[test]
    fn pytest_output_gives_the_failing_ids_without_their_reasons() {
        let out = "FAILED tests/test_a.py::test_x - AssertionError: 1 != 2\nFAILED tests/test_b.py::test_y\n==== 2 failed in 0.31s ====\n";
        assert_eq!(failure_signature(out), "failing: tests/test_a.py::test_x, tests/test_b.py::test_y");
    }

    #[test]
    fn python_unittest_output_gives_the_failing_tests() {
        let out = "FAIL: test_x (pkg.tests.A)\nERROR: test_y (pkg.tests.B)\nRan 2 tests in 0.002s\nFAILED (failures=1, errors=1)\n";
        assert_eq!(failure_signature(out), "failing: test_x (pkg.tests.A), test_y (pkg.tests.B)");
    }

    #[test]
    fn plain_text_uses_the_last_lines_with_numbers_durations_hashes_and_temp_paths_blanked() {
        let one = "boot\nreading /tmp/abc123/data.json\nerror 42 after 1.25s in build 5ae24a5b1be3f9c4\nno such file\n";
        let two = "boot\nreading /private/var/folders/zz/T/xyz/data.json\nerror 7 after 9.00s in build 1234abcd9999\nno such file\n";
        assert_eq!(failure_signature(one), failure_signature(two));
        assert_eq!(failure_signature(one), "boot\nreading <tmp>\nerror # after #.#s in build <hex>\nno such file");
    }

    #[test]
    fn plain_text_that_ends_differently_has_a_different_signature() {
        assert_ne!(failure_signature("a\nno such file\n"), failure_signature("a\npermission denied\n"));
    }

    #[test]
    fn only_the_last_twenty_lines_count() {
        let mut text: String = (0..30).map(|i| format!("noise line {}\n", i * 1000)).collect();
        text.push_str("the end\n");
        let sig = failure_signature(&text);
        assert_eq!(sig.lines().count(), TAIL_LINES);
        assert!(sig.ends_with("the end"));
    }

    #[test]
    fn output_with_nothing_in_it_has_an_empty_signature() {
        assert_eq!(failure_signature(""), "");
        assert_eq!(failure_signature("\n  \n"), "");
    }

    #[test]
    fn a_long_signature_is_cut_for_showing() {
        let long = "x".repeat(2000);
        assert!(shown(&long).chars().count() <= SHOWN_CHARS + 1);
        assert_eq!(shown("short"), "short");
    }
}
