//! Where a task's work happens: what Nanika says about the channel's repository, where the folder
//! came from, and the words that say it in the plan.
//!
//! Only used while the config asks for it (`ServeConfig::places`). The loop asks Nanika with
//! `nika mac where --channel <id>`, tells it what this computer has with `nika mac sync`, and
//! says in the plan, before anybody approves it, which folder the run works in, which commit it
//! starts from, which computer it is on and which branch the work is meant to land in.

use crate::state::WorkSeen;

use nk_core::env::Clean;
use nk_core::{Event, EventKind, Fault, Named, Outcome, cleaned};
use nk_nika::Arg;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Where the folder of a request came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// Nanika's answer for the task's channel.
    Nika,
    /// The `channels` map of this computer's settings, because Nanika said the channel has no
    /// repository.
    Settings,
    /// The `channels` map of this computer's settings, because Nanika could not be asked (its
    /// program is too old to know the `mac` command). Nothing is known of what Nanika would say.
    SettingsUnasked,
    /// A `repo:` word in the request.
    Request,
}

/// What `nika mac where --channel <id>` printed. Read leniently: unknown fields are ignored and
/// an optional field may be missing (or null, as `copy.changed_files` may now be).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct MacWhere {
    #[serde(default)]
    pub repository: Option<NikaRepository>,
    #[serde(default)]
    pub machine: Option<NikaMachine>,
    #[serde(default)]
    pub copy: Option<NikaCopy>,
    /// One sentence, present only when `copy` is null because this computer has a folder for the
    /// repository and could not look at it (git did not answer in time, the folder is gone, git
    /// failed). Then the task waits; it is not told that there is no folder.
    #[serde(default)]
    pub problem: Option<String>,
}

/// The repository Nanika has for a channel.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct NikaRepository {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub default_branch: Option<String>,
}

/// This computer, as Nanika knows it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct NikaMachine {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: String,
}

/// The main folder this computer keeps for the repository.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct NikaCopy {
    pub path: PathBuf,
}

/// Reads what `nika mac where` printed.
pub(crate) fn parse_mac_where(json: &str) -> Outcome<MacWhere> {
    serde_json::from_str(json).map_err(|e| Fault::io(format!("nika mac where printed something unreadable: {e}")))
}

/// `nika mac where --channel <id>`.
pub(crate) fn mac_where_args(channel: &str) -> Vec<Arg> {
    vec![Arg::literal("mac"), Arg::literal("where"), Arg::literal("--channel"), Arg::exact(channel)]
}

/// `nika mac sync`.
pub(crate) fn mac_sync_args() -> Vec<Arg> {
    vec![Arg::literal("mac"), Arg::literal("sync")]
}

/// Whether a `nika` failure says the program does not know the `mac` command itself (it is too
/// old). Only that counts: an unknown channel, an unknown machine or any other failure is not an
/// old `nika`, and must not make the loop fall back to the settings.
pub(crate) fn lacks_mac(message: &str) -> bool {
    let text = message.to_lowercase();
    ["unknown command", "unrecognized command", "unknown subcommand", "no such command"].iter().any(|phrase| {
        text.match_indices(phrase).any(|(at, _)| {
            let rest = text[at + phrase.len()..].trim_start_matches(|c: char| !c.is_alphanumeric());
            let word: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_').collect();
            word == "mac"
        })
    })
}

/// Everything the loop knows about where one task's work will happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskPlace {
    /// The folder the run works in (the repository's main folder).
    pub path: PathBuf,
    pub source: Source,
    /// Nanika's repository, when Nanika named one for the channel.
    pub repository: Option<NikaRepository>,
    /// This computer, as Nanika or the settings name it.
    pub machine: Option<Named>,
}

impl TaskPlace {
    /// The branch a run starts from when its mission names none: Nanika's default branch for the
    /// repository.
    pub(crate) fn default_branch(&self) -> Option<&str> {
        self.repository.as_ref().and_then(|r| r.default_branch.as_deref()).filter(|b| !b.is_empty())
    }

    /// The repository as the team names it, for the run's `PlaceRecorded` event. Only a
    /// repository Nanika named counts.
    pub(crate) fn repository_named(&self) -> Option<Named> {
        self.repository.as_ref().filter(|r| !r.name.is_empty()).map(|r| Named { id: r.id.clone(), name: r.name.clone() })
    }

    /// The name of the repository for words: Nanika's, else the folder's.
    pub(crate) fn name(&self) -> String {
        self.repository
            .as_ref()
            .map(|r| r.name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| self.path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
    }
}

/// What a runner built for one task is told about where its runs happen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunPlace {
    /// The repository as the team names it, when Nanika named one for the channel.
    pub repository: Option<Named>,
    /// The computer the run is on.
    pub machine: Option<Named>,
}

/// A path with the home folder written as `~`.
pub(crate) fn display_path(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// What a plan says about where the run will start and land.
pub(crate) struct Start<'a> {
    pub commit: &'a str,
    pub base_ref: Option<&'a str>,
    pub target: Option<&'a str>,
}

/// The plan's second sentence: where the run works, where it starts, which computer it is on,
/// and where the work is meant to land. It becomes part of the plan message, which is cleaned
/// as a whole (see [`plan_text_with`]).
pub(crate) fn where_sentence(place: &TaskPlace, start: &Start, machine: Option<&str>) -> String {
    let path = display_path(&place.path);
    let head = match place.source {
        Source::Nika => format!("{} ({path})", place.name()),
        Source::Settings => format!("{path} (set in this Mac's nk settings: the channel has no repository in Nanika yet)"),
        Source::SettingsUnasked => format!("{path} (set in this Mac's nk settings)"),
        Source::Request => format!("{path} (named in the request)"),
    };
    let short: String = start.commit.chars().take(7).collect();
    let mut text = format!("It works in {head}");
    match start.base_ref {
        Some(name) => text.push_str(&format!(" from {name} at {short}")),
        None => text.push_str(&format!(" at {short}")),
    }
    if let Some(machine) = machine {
        text.push_str(&format!(", on {machine}"));
    }
    if let Some(target) = start.target {
        text.push_str(&format!(", and is meant to land in {target}"));
    }
    text.push('.');
    text
}


/// This repository has no folder on this computer.
pub(crate) fn no_folder_text(repository: &str) -> Clean {
    cleaned!("This channel's repository is {repository}, and this Mac has no folder for it yet. Add one in Nanika, or run `nika mac add {repository} <folder>`, then ask again.")
}

/// Said when the start of the workspace is not the commit the plan said.
pub(crate) fn start_moved_text(commit: &str, name: Option<&str>) -> Clean {
    let short: String = commit.chars().take(7).collect();
    match name {
        Some(name) => cleaned!("The start moved since the plan: now {short} ({name})."),
        None => cleaned!("The start moved since the plan: now {short}."),
    }
}

/// The flags that clear the folder, repository and branch of the agent's state.
pub(crate) fn clear_flags() -> Vec<Arg> {
    vec![Arg::literal("--folder"), Arg::exact(""), Arg::literal("--repo"), Arg::exact(""), Arg::literal("--branch"), Arg::exact("")]
}

/// The flags that say where the agent works: the run's folder, the repository's name and the
/// run's branch (left out for a mission with no repository). All of it is exact.
pub(crate) fn work_flags(seen: &WorkSeen) -> Vec<Arg> {
    let mut flags = vec![Arg::literal("--folder"), Arg::exact(seen.folder.as_str()), Arg::literal("--repo"), Arg::exact(seen.repo.as_str())];
    if !seen.branch.is_empty() {
        flags.push(Arg::literal("--branch"));
        flags.push(Arg::exact(seen.branch.as_str()));
    }
    flags
}

/// Follows the events of one run and knows where the agent works: the run's folder once its
/// workspace is ready, the repository's name (Nanika's, else the repository folder's, else the run
/// folder's) and the run's branch. It is fed by the loop's own reporter, so the place can be kept
/// in the state file and a restart says it in its first state.
#[derive(Default)]
pub(crate) struct WorkFollower {
    repo_folder: Option<PathBuf>,
    workspace: Option<(PathBuf, String)>,
    repository: Option<String>,
    last: Option<WorkSeen>,
}

impl WorkFollower {
    /// A follower that already knows what a run's log held (a run carried on after a restart).
    pub(crate) fn after(history: &[Event]) -> Self {
        let mut follower = Self::default();
        for event in history {
            follower.observe(event);
        }
        follower
    }

    /// Learns from one event. `Some` when where the agent works is known now and is not what was
    /// last given.
    pub(crate) fn observe(&mut self, event: &Event) -> Option<WorkSeen> {
        match &event.kind {
            EventKind::RunStarted { repo, .. } => self.repo_folder.clone_from(repo),
            EventKind::WorkspaceReady { path, branch, .. } => self.workspace = Some((path.clone(), branch.clone())),
            EventKind::PlaceRecorded { repository, .. } => self.repository = repository.as_ref().map(|r| r.name.clone()),
            _ => return None,
        }
        let (folder, branch) = self.workspace.as_ref()?;
        let name_of = |path: &Path| path.file_name().map(|n| n.to_string_lossy().into_owned());
        let repo = self
            .repository
            .clone()
            .or_else(|| self.repo_folder.as_deref().and_then(name_of))
            .or_else(|| name_of(folder))
            .unwrap_or_default();
        let now = WorkSeen { folder: folder.display().to_string(), repo, branch: branch.clone() };
        if self.last.as_ref() == Some(&now) {
            return None;
        }
        self.last = Some(now.clone());
        Some(now)
    }
}

/// Whether an error says the program does not know a flag it was given.
pub(crate) fn refuses_flags(message: &str) -> bool {
    let text = message.to_lowercase();
    let unknown = text.contains("unknown") || text.contains("unexpected") || text.contains("unrecognized") || text.contains("not defined");
    unknown && (text.contains("flag") || text.contains("argument") || text.contains("option") || text.contains("--folder") || text.contains("--repo") || text.contains("--branch"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nika_place() -> TaskPlace {
        TaskPlace {
            path: PathBuf::from("/Users/example/dev/crew"),
            source: Source::Nika,
            repository: Some(NikaRepository { id: Some("repo_1".into()), name: "crew".into(), default_branch: Some("lead/trunk".into()) }),
            machine: Some(Named { id: Some("mch_1".into()), name: "Joan's MacBook".into() }),
        }
    }

    const START: Start = Start { commit: "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0", base_ref: Some("lead/trunk"), target: Some("lead/trunk") };

    #[test]
    fn the_five_sentences_say_where_the_folder_came_from() {
        let nika = nika_place();
        assert_eq!(
            where_sentence(&nika, &START, Some("Joan's MacBook")),
            "It works in crew (/Users/example/dev/crew) from lead/trunk at a1b2c3d, on Joan's MacBook, and is meant to land in lead/trunk."
        );
        let settings = TaskPlace { source: Source::Settings, repository: None, ..nika_place() };
        assert_eq!(
            where_sentence(&settings, &START, Some("Joan's MacBook")),
            "It works in /Users/example/dev/crew (set in this Mac's nk settings: the channel has no repository in Nanika yet) from lead/trunk at a1b2c3d, on Joan's MacBook, and is meant to land in lead/trunk."
        );
        let unasked = TaskPlace { source: Source::SettingsUnasked, repository: None, ..nika_place() };
        assert_eq!(
            where_sentence(&unasked, &START, Some("Joan's MacBook")),
            "It works in /Users/example/dev/crew (set in this Mac's nk settings) from lead/trunk at a1b2c3d, on Joan's MacBook, and is meant to land in lead/trunk."
        );
        let request = TaskPlace { source: Source::Request, repository: None, ..nika_place() };
        assert_eq!(
            where_sentence(&request, &START, Some("Joan's MacBook")),
            "It works in /Users/example/dev/crew (named in the request) from lead/trunk at a1b2c3d, on Joan's MacBook, and is meant to land in lead/trunk."
        );
    }

    #[test]
    fn what_is_not_known_is_left_out_of_the_sentence() {
        let bare = Start { commit: "a1b2c3d4", base_ref: None, target: None };
        assert_eq!(where_sentence(&nika_place(), &bare, None), "It works in crew (/Users/example/dev/crew) at a1b2c3d.");
        let no_machine = Start { commit: "a1b2c3d4", base_ref: Some("origin/main"), target: Some("main") };
        assert_eq!(
            where_sentence(&nika_place(), &no_machine, None),
            "It works in crew (/Users/example/dev/crew) from origin/main at a1b2c3d, and is meant to land in main."
        );
    }

    #[test]
    fn the_home_folder_is_written_as_a_tilde() {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return };
        assert_eq!(display_path(&home), "~");
        assert_eq!(display_path(&home.join("code").join("crew")), "~/code/crew");
        assert_eq!(display_path(Path::new("/elsewhere/crew")), "/elsewhere/crew");
    }

    #[test]
    fn the_plan_text_is_the_steps_with_the_place_sentence_as_its_second_line() {
        let spec = nk_core::MissionSpec { title: "Add a parser".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        let text = crate::text::plan_text(&spec, "PHASE: a | OBJECTIVE: b", &["flagged".into()], "It works in crew (/r).", false, true);
        assert!(text.starts_with("The plan for \"Add a parser\": 0 steps.\nIt works in crew (/r).\n\n"), "{text}");
        assert!(text.contains("Look at these before you approve:\n- flagged\n\n```\nPHASE: a | OBJECTIVE: b\n```"), "{text}");
        assert!(text.ends_with("Say run or stop, or write what to change and I will plan again."), "{text}");
        let revised = crate::text::plan_text(&spec, "m", &[], "S.", true, false);
        assert!(revised.starts_with("The revised plan for \"Add a parser\": 0 steps.\nS.\n\n"), "{revised}");
        assert!(revised.contains("The plan checker flagged nothing."), "{revised}");
        assert!(revised.ends_with("Say run or stop."), "{revised}");
    }

    #[test]
    fn nikas_answer_is_read_leniently() {
        let full = parse_mac_where(
            r#"{"repository": {"id": "repo_01J", "name": "crew", "default_branch": "lead/trunk", "extra": 1},
                "machine": {"id": "mch_01J", "name": "Joan's MacBook"},
                "copy": {"id": "copy_1", "path": "/Users/example/dev/crew", "kind": "main", "branch": "lead/trunk", "head": "abc", "changed_files": 0}}"#,
        )
        .unwrap();
        assert_eq!(full.copy.unwrap().path, PathBuf::from("/Users/example/dev/crew"));
        assert_eq!(full.repository.unwrap().default_branch.as_deref(), Some("lead/trunk"));
        assert_eq!(full.problem, None);
        let none = parse_mac_where(r#"{"repository": null, "machine": {"id": "m", "name": "Mac"}, "copy": null}"#).unwrap();
        assert!(none.repository.is_none() && none.copy.is_none());
        assert_eq!(parse_mac_where("{}").unwrap(), MacWhere::default());
        assert!(parse_mac_where("not json").is_err());
    }

    #[test]
    fn a_null_number_of_changed_files_and_a_problem_sentence_are_read() {
        let answer = parse_mac_where(
            r#"{"repository": {"id": "r", "name": "crew"},
                "copy": {"path": "/p", "branch": "x", "changed_files": null},
                "problem": "git did not answer in time"}"#,
        )
        .unwrap();
        assert_eq!(answer.copy.unwrap().path, PathBuf::from("/p"));
        assert_eq!(answer.problem.as_deref(), Some("git did not answer in time"));
        let null_problem = parse_mac_where(r#"{"repository": {"name": "crew"}, "copy": null, "problem": null}"#).unwrap();
        assert_eq!(null_problem.problem, None);
    }

    #[test]
    fn an_old_nika_is_told_by_its_error_naming_an_unknown_mac_command() {
        assert!(lacks_mac("nika mac exited with code 1: unknown command \"mac\"; run `nika help`"));
        assert!(!lacks_mac("nika mac exited with code 1: cannot reach the server"));
    }

    #[test]
    fn the_words_for_a_missing_folder_and_a_moved_start() {
        assert_eq!(
            no_folder_text("crew"),
            "This channel's repository is crew, and this Mac has no folder for it yet. Add one in Nanika, or run `nika mac add crew <folder>`, then ask again."
        );
        assert_eq!(start_moved_text("a1b2c3d4e5", Some("origin/lead/trunk")), "The start moved since the plan: now a1b2c3d (origin/lead/trunk).");
        assert_eq!(start_moved_text("a1b2c3d4e5", None), "The start moved since the plan: now a1b2c3d.");
    }

    #[test]
    fn a_task_place_names_its_repository_and_default_branch() {
        let place = nika_place();
        assert_eq!(place.name(), "crew");
        assert_eq!(place.default_branch(), Some("lead/trunk"));
        assert_eq!(place.repository_named(), Some(Named { id: Some("repo_1".into()), name: "crew".into() }));
        let plain = TaskPlace { source: Source::Request, repository: None, ..place };
        assert_eq!(plain.name(), "crew", "the folder's name when Nanika has none");
        assert_eq!(plain.default_branch(), None);
        assert_eq!(plain.repository_named(), None);
    }

    // ------------------------------------------------------------- round 8: where the agent works

    fn event(kind: EventKind) -> Event {
        Event { seq: 1, at_ms: 1, run: "run_1".into(), phase: None, attempt: None, kind }
    }

    fn started(repo: Option<&str>) -> Event {
        let spec = nk_core::MissionSpec { title: "t".into(), repo: repo.map(PathBuf::from), base: None, allow_unchecked: true, phases: vec![] };
        event(EventKind::RunStarted { title: "t".into(), repo: spec.repo.clone(), phases: vec![], spec, effort_recorded: false })
    }

    fn ready() -> Event {
        event(EventKind::WorkspaceReady { path: "/wt/run_1".into(), branch: "nk/run_1".into(), base_commit: "abc".into() })
    }

    #[test]
    fn the_follower_knows_where_the_agent_works_once_the_workspace_is_ready_and_says_a_change_once() {
        let mut follower = WorkFollower::default();
        assert_eq!(follower.observe(&started(Some("/home/example/dev/crew"))), None, "no workspace yet");
        assert_eq!(
            follower.observe(&ready()),
            Some(WorkSeen { folder: "/wt/run_1".into(), repo: "crew".into(), branch: "nk/run_1".into() }),
            "the repository folder's name when Nanika has none"
        );
        assert_eq!(follower.observe(&ready()), None, "the same place is not said twice");
        let placed = event(EventKind::PlaceRecorded { repository: Some(Named { id: None, name: "Nanika App".into() }), machine: None, base_ref: None, target: None, target_commit: None });
        assert_eq!(follower.observe(&placed).map(|seen| seen.repo), Some("Nanika App".to_string()), "Nanika's name wins when it arrives");
        let bare = WorkFollower::after(&[started(None), ready()]);
        assert_eq!(bare.last.map(|seen| seen.repo), Some("run_1".to_string()), "else the run folder's name");
    }

    #[test]
    fn the_flags_that_say_where_the_agent_works_are_exact_and_leave_out_an_empty_branch() {
        let seen = WorkSeen { folder: "/wt/run_1".into(), repo: "crew".into(), branch: "nk/run_1".into() };
        let flags = work_flags(&seen);
        assert_eq!(flags, ["--folder", "/wt/run_1", "--repo", "crew", "--branch", "nk/run_1"]);
        assert!(flags.iter().all(|flag| !flag.is_words()));
        assert_eq!(work_flags(&WorkSeen { branch: String::new(), ..seen }), ["--folder", "/wt/run_1", "--repo", "crew"]);
        assert_eq!(clear_flags(), ["--folder", "", "--repo", "", "--branch", ""]);
    }
}
