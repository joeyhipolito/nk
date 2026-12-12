//! Loading a mission for the commands, and printing it for `nk check`.

use crate::fmt;
use crate::narrate::{kind_word, runtime_word, tier_word};
use nk_core::{CheckSpec, Fault, FaultKind, MissionSpec, Outcome};
use std::path::Path;

/// Loads and validates a mission file.
///
/// `allow_unchecked` is `nk run --allow-unchecked`. `nk-spec` only accepts a work phase
/// without a `CHECK` when the file's own front matter says `allow_unchecked: true`, so when
/// the plain parse fails and the flag is set, the file is parsed once more with that line
/// added. Line numbers in any error from that second parse are moved back so they point
/// at the file as the person wrote it.
pub(crate) fn load(path: &Path, allow_unchecked: bool) -> Outcome<MissionSpec> {
    match nk_spec::load_mission(path) {
        Ok(mut spec) => {
            spec.allow_unchecked |= allow_unchecked;
            Ok(spec)
        }
        Err(first) if allow_unchecked && first.kind == FaultKind::Invalid => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| Fault::io(format!("cannot read mission file {}: {e}", path.display())))?;
            let (injected, added) = add_allow_unchecked(&text);
            match nk_spec::parse_mission(&injected, path) {
                Ok(mut spec) => {
                    spec.allow_unchecked = true;
                    Ok(spec)
                }
                Err(second) => Err(Fault::new(second.kind, shift_lines(&second.message, added))),
            }
        }
        Err(fault) => Err(fault),
    }
}

/// The mission text with `allow_unchecked: true` in its front matter, and how many lines
/// that added at the top of the file.
fn add_allow_unchecked(text: &str) -> (String, usize) {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    match body.split_once('\n') {
        Some((first, rest)) if first.trim_end() == "---" => (format!("---\nallow_unchecked: true\n{rest}"), 1),
        _ => (format!("---\nallow_unchecked: true\n---\n{body}"), 3),
    }
}

/// Subtracts `by` from every `line N` number in `message`.
fn shift_lines(message: &str, by: usize) -> String {
    let mut out = String::new();
    let mut rest = message;
    while let Some(at) = rest.find("line ") {
        let (head, tail) = rest.split_at(at + 5);
        out.push_str(head);
        let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
        match digits.parse::<usize>() {
            Ok(n) => {
                out.push_str(&n.saturating_sub(by).to_string());
                rest = &tail[digits.len()..];
            }
            Err(_) => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

fn check_line(check: &CheckSpec) -> String {
    format!("check {}: {} (timeout {})", check.name, fmt::command_text(&check.argv), fmt::duration(check.timeout_secs.saturating_mul(1_000)))
}

/// What `nk check` prints: the mission's title and place, then every phase in the order
/// it will run, with its dependencies and checks. A check's command is shown as the person
/// wrote it (see [`fmt::command_text`]).
pub(crate) fn check_text(spec: &MissionSpec) -> String {
    let mut lines = vec![format!("mission: {}", spec.title)];
    if let Some(repo) = &spec.repo {
        lines.push(format!("repo:    {}", repo.display()));
    }
    if let Some(base) = &spec.base {
        lines.push(format!("base:    {base}"));
    }
    if spec.allow_unchecked {
        lines.push("allow_unchecked: work phases may have no check".to_string());
    }
    lines.push(format!("{}, in run order:", fmt::count(spec.phases.len(), "phase")));
    for (i, phase) in spec.phases.iter().enumerate() {
        let mut facts = vec![kind_word(phase.kind).to_string()];
        if let Some(persona) = &phase.persona {
            facts.push(format!("persona {persona}"));
        }
        if let Some(tier) = phase.tier {
            facts.push(format!("tier {}", tier_word(tier)));
        }
        if let Some(runtime) = phase.runtime {
            facts.push(format!("runtime {}", runtime_word(runtime)));
        }
        if let Some(attempts) = phase.max_attempts {
            facts.push(format!("{} allowed", fmt::count(attempts as usize, "attempt")));
        }
        if let Some(secs) = phase.timeout_secs {
            facts.push(format!("timeout {}", fmt::duration(secs.saturating_mul(1_000))));
        }
        lines.push(format!("{:>3}. {} [{}]", i + 1, phase.id, facts.join(", ")));
        lines.push(format!("     objective: {}", fmt::clip(fmt::first_line(&phase.objective), 120)));
        if !phase.skills.is_empty() {
            lines.push(format!("     skills: {}", phase.skills.join(", ")));
        }
        if !phase.depends.is_empty() {
            let deps: Vec<&str> = phase.depends.iter().map(|d| d.as_str()).collect();
            lines.push(format!("     depends on: {}", deps.join(", ")));
        }
        for check in &phase.checks {
            lines.push(format!("     {}", check_line(check)));
        }
        if phase.checks.is_empty() {
            lines.push("     no checks".to_string());
        }
    }
    // What a check reads that it cannot mean to (see `nk_plan::reading_concerns`): things a
    // person reads before running, not refusals; the exit code stays 0.
    let concerns = nk_plan::reading_concerns(spec);
    if !concerns.is_empty() {
        lines.push(format!("{}:", fmt::count(concerns.len(), "concern")));
        lines.extend(concerns.iter().map(|c| format!("  - {c}")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, text: &str) -> std::path::PathBuf {
        let path = dir.join("m.md");
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn a_mission_with_checks_loads_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "# Job\nPHASE: a | OBJECTIVE: do | CHECK: true\n");
        let spec = load(&path, false).unwrap();
        assert!(!spec.allow_unchecked);
        assert_eq!(spec.phases.len(), 1);
    }

    #[test]
    fn an_unchecked_work_phase_is_refused_unless_the_flag_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "# Job\nPHASE: a | OBJECTIVE: do\n");
        assert!(load(&path, false).unwrap_err().message.contains("has no CHECK"));
        let spec = load(&path, true).unwrap();
        assert!(spec.allow_unchecked);
        assert_eq!(spec.title, "Job", "the added header must not change the title");
    }

    #[test]
    fn the_flag_also_works_with_existing_front_matter() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "---\ntitle: Mine\n---\nPHASE: a | OBJECTIVE: do\n");
        let spec = load(&path, true).unwrap();
        assert!(spec.allow_unchecked);
        assert_eq!(spec.title, "Mine");
    }

    #[test]
    fn errors_after_the_flag_still_point_at_the_original_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "# Job\nPHASE: a | OBJECTIVE: do\nPHASE: a | OBJECTIVE: again\n");
        let fault = load(&path, true).unwrap_err();
        assert!(fault.message.contains("line 3: duplicate phase id `a` (first defined on line 2)"), "{fault}");
    }

    #[test]
    fn a_missing_file_stays_an_io_fault_even_with_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let fault = load(&dir.path().join("nope.md"), true).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Io);
    }

    #[test]
    fn line_shifting_changes_only_line_numbers() {
        assert_eq!(shift_lines("m.md: line 5: x (first defined on line 4); the line is long", 3), "m.md: line 2: x (first defined on line 1); the line is long");
        assert_eq!(shift_lines("no numbers here", 3), "no numbers here");
        assert_eq!(shift_lines("line 1", 3), "line 0");
    }

    #[test]
    fn check_text_lists_phases_in_order_with_dependencies_and_the_commands_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "---\ntitle: Parser\nbase: main\n---\n\
             PHASE: build | OBJECTIVE: Add the parser | PERSONA: senior-backend-engineer | TIER: think | CHECK: cargo test -p parser | CHECK: lint=cargo clippy | TIMEOUT: 15m\n\
             PHASE: review | OBJECTIVE: Review it | PERSONA: staff-code-reviewer | DEPENDS: build\n",
        );
        let text = check_text(&load(&path, false).unwrap());
        let expected = "\
mission: Parser
base:    main
2 phases, in run order:
  1. build [work, persona senior-backend-engineer, tier think, timeout 15m00s]
     objective: Add the parser
     check check-1: cargo test -p parser (timeout 10m00s)
     check lint: cargo clippy (timeout 10m00s)
  2. review [review, persona staff-code-reviewer]
     objective: Review it
     depends on: build
     no checks";
        assert_eq!(text, expected);
    }

    #[test]
    fn a_check_with_a_pipe_shows_the_script_not_the_shell_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "PHASE: a | OBJECTIVE: do it | CHECK: cargo test | tail -n 5\n");
        let text = check_text(&load(&path, false).unwrap());
        assert!(text.contains("     check check-1: cargo test | tail -n 5 (timeout 10m00s)"), "{text}");
        assert!(!text.contains("pipefail"), "{text}");
    }

    #[test]
    fn a_check_that_is_a_plain_argv_is_shown_quoted() {
        let spec = MissionSpec {
            title: "T".into(),
            repo: None,
            base: None,
            allow_unchecked: false,
            phases: vec![nk_core::PhaseSpec {
                id: "a".into(),
                kind: nk_core::PhaseKind::Work,
                objective: "do it".into(),
                persona: None,
                skills: vec![],
                depends: vec![],
                runtime: None,
                tier: None,
                checks: vec![CheckSpec { name: "grep".into(), argv: vec!["grep".into(), "a b".into(), "x".into()], timeout_secs: 5 }],
                max_attempts: None,
                timeout_secs: None,
            }],
        };
        assert!(check_text(&spec).contains("     check grep: grep 'a b' x (timeout 5.0s)"), "{}", check_text(&spec));
    }
}
