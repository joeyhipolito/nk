//! The line `nk status` and `nk timeline` say about where a run works and where its work is
//! meant to land, built from what the run's log recorded about its place.

use nk_log::RunState;
use std::path::Path;

/// A commit cut to seven digits.
fn seven(commit: &str) -> String {
    commit.chars().take(7).collect()
}

/// The folder's own name, for a run whose repository Nanika did not name.
fn folder_name(path: &Path) -> Option<String> {
    path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// One line in plain words, for example "works in crew, from lead/trunk at a1b2c3d, on Joan's
/// MacBook; meant to land in lead/trunk (at a1b2c3d when it started)". `None` when the run did
/// not record a place (a log from before places existed): nothing is said then. A part that is
/// not known is left out.
pub(crate) fn place_line(state: &RunState) -> Option<String> {
    let place = state.place.as_ref()?;
    let mut clauses: Vec<String> = Vec::new();
    let repository = place.repository.as_ref().map(|r| r.name.clone()).filter(|n| !n.is_empty()).or_else(|| state.repo.as_deref().and_then(folder_name));
    if let Some(name) = repository {
        clauses.push(format!("works in {name}"));
    }
    let base_commit = state.workspace.as_ref().map(|w| w.base_commit.as_str()).filter(|c| !c.is_empty());
    match (place.base_ref.as_deref(), base_commit) {
        (Some(name), Some(commit)) => clauses.push(format!("from {name} at {}", seven(commit))),
        (Some(name), None) => clauses.push(format!("from {name}")),
        (None, Some(commit)) => clauses.push(format!("from {}", seven(commit))),
        (None, None) => {}
    }
    if let Some(machine) = place.machine.as_ref().filter(|m| !m.name.is_empty()) {
        clauses.push(format!("on {}", machine.name));
    }
    let mut line = clauses.join(", ");
    if let Some(target) = place.target.as_deref() {
        let landing = match place.target_commit.as_deref().filter(|c| !c.is_empty()) {
            Some(commit) => format!("meant to land in {target} (at {} when it started)", seven(commit)),
            None => format!("meant to land in {target}"),
        };
        line = if line.is_empty() { landing } else { format!("{line}; {landing}") };
    }
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::{Event, EventKind, Named, RunId};

    fn fold(kinds: Vec<EventKind>) -> RunState {
        let events: Vec<Event> = kinds
            .into_iter()
            .enumerate()
            .map(|(i, kind)| Event { seq: i as u64 + 1, at_ms: 1_000 + i as u64, run: RunId::from("run_x"), phase: None, attempt: None, kind })
            .collect();
        RunState::fold(&events)
    }

    fn started(repo: Option<&str>) -> EventKind {
        let spec = nk_core::MissionSpec { title: "T".into(), repo: repo.map(Into::into), base: None, allow_unchecked: true, phases: vec![] };
        EventKind::RunStarted { title: "T".into(), repo: spec.repo.clone(), phases: vec![], spec, effort_recorded: false }
    }

    fn ready() -> EventKind {
        EventKind::WorkspaceReady { path: "/w/run_x".into(), branch: "nk/run_x".into(), base_commit: "a1b2c3d4e5f6".into() }
    }

    fn placed(repository: Option<&str>, machine: Option<&str>, base_ref: Option<&str>, target: Option<&str>, target_commit: Option<&str>) -> EventKind {
        EventKind::PlaceRecorded {
            repository: repository.map(|name| Named { id: Some("repo_1".into()), name: name.into() }),
            machine: machine.map(|name| Named { id: None, name: name.into() }),
            base_ref: base_ref.map(str::to_string),
            target: target.map(str::to_string),
            target_commit: target_commit.map(str::to_string),
        }
    }

    #[test]
    fn everything_known_is_said_in_one_line() {
        let state = fold(vec![
            started(Some("/home/example/dev/crew")),
            ready(),
            placed(Some("crew"), Some("Joan's MacBook"), Some("lead/trunk"), Some("lead/trunk"), Some("a1b2c3d4e5f6")),
        ]);
        assert_eq!(
            place_line(&state).as_deref(),
            Some("works in crew, from lead/trunk at a1b2c3d, on Joan's MacBook; meant to land in lead/trunk (at a1b2c3d when it started)")
        );
    }

    #[test]
    fn a_part_that_is_not_known_is_left_out() {
        // No repository named by Nanika: the repository's folder stands in. No target commit.
        let state = fold(vec![started(Some("/home/example/dev/crew")), ready(), placed(None, None, Some("origin/main"), Some("main"), None)]);
        assert_eq!(place_line(&state).as_deref(), Some("works in crew, from origin/main at a1b2c3d; meant to land in main"));
        // Only a computer is known (a mission with no repository).
        let machine_only = fold(vec![started(None), placed(None, Some("Mac"), None, None, None)]);
        assert_eq!(place_line(&machine_only).as_deref(), Some("on Mac"));
        // Only a landing is known.
        let landing = fold(vec![started(None), placed(None, None, None, Some("main"), None)]);
        assert_eq!(place_line(&landing).as_deref(), Some("meant to land in main"));
    }

    #[test]
    fn a_run_logged_before_places_existed_says_nothing() {
        assert_eq!(place_line(&fold(vec![started(Some("/r")), ready()])), None);
        assert_eq!(place_line(&fold(vec![started(None), placed(None, None, None, None, None)])), None);
    }
}
