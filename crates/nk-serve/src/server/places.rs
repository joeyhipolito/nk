//! Where a task's work happens, as far as the loop is concerned: finding the folder (a `repo:`
//! word, Nanika's answer for the channel, this computer's settings), saying in the plan where the
//! run will start and land, and telling Nanika what this computer has.
//!
//! All of it is off unless the config asks for it (`ServeConfig::places`).

use super::{Defer, Server};
use crate::nika::Task;
use crate::place::{RunPlace, Source, Start, TaskPlace, lacks_mac, mac_sync_args, mac_where_args, parse_mac_where, where_sentence};
use crate::request::parse_request;
use nk_core::env::{Clean, clean};
use nk_core::{FaultKind, Named, Outcome, cleaned};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// What looking for a task's folder found.
pub(super) enum Located {
    /// A folder, from Nanika or from this computer's settings.
    Folder(PathBuf),
    /// Nanika names a repository for the channel, but this computer has no folder for it. The
    /// settings are not used then. The name is the repository's.
    NoFolder(String),
    /// Nothing names a folder: the mission has no repository.
    Nothing,
}

/// What a plan says about where its run would start and land.
pub(super) struct PlanWhere {
    /// The plan's second sentence.
    pub sentence: String,
    /// The warning that the branch here and its copy on the remote have gone separate ways.
    pub warning: Option<String>,
}

/// A task that is waiting for Nanika to say where its channel's code is.
pub(crate) struct Waiting {
    /// When it first had to wait.
    pub since: Instant,
    /// Whether its thread has been told. It is told once.
    pub said: bool,
    /// Why it waits, in plain words.
    pub reason: String,
}

/// What the thread is told when a task has waited a long time for Nanika to say where its
/// channel's code is. Said once.
pub(super) fn waiting_text(reason: &str) -> Clean {
    cleaned!(
        "Still waiting to start: Nanika has not been able to say where this channel's code is ({reason}). I keep trying every few seconds and will start as soon as it answers; this is the only time I will say so."
    )
}

/// What the thread is told when a plan saved before a restart is not carried on because the
/// folder for the task is not the one it was planned for. `old` and `new` are the folders; none
/// means the task has no folder.
pub(super) fn place_changed_text(old: Option<&Path>, new: Option<&Path>) -> Clean {
    let show = |folder: Option<&Path>| folder.map_or("no folder".to_string(), |path| path.display().to_string());
    cleaned!(
        "The place changed while I was stopped: the plan was made for {}, and this channel's code is now in {}. The old plan is dropped and I am planning again.",
        show(old),
        show(new)
    )
}

impl Server<'_> {
    /// The computer, as this computer's settings name it (no id).
    fn local_machine(&self) -> Option<Named> {
        self.config.machine.clone().filter(|name| !name.is_empty()).map(|name| Named { id: None, name })
    }

    fn remember_place(&self, task: &Task, place: TaskPlace) {
        self.places.lock().unwrap_or_else(PoisonError::into_inner).insert(task.id.clone(), place);
    }

    /// Whether this `nika` was found to have no `mac` command recently enough to be believed. The
    /// loop remembers it for `ServeConfig::place_memory` and then asks again, so a `nika` that was
    /// upgraded while the loop stayed up is used.
    fn nika_lacks_mac(&self) -> bool {
        self.no_mac
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|since| since.elapsed() < self.config.place_memory)
    }

    /// Notes that this `nika` has no `mac` command, now.
    fn mark_no_mac(&self) {
        *self.no_mac.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    /// Records why a task is waiting for Nanika and says it must wait. The first reason is kept
    /// with the time it began; a later one replaces the words only.
    fn defer(&self, task: &Task, reason: String) -> Defer {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = waiting.entry(task.id.clone()).or_insert_with(|| Waiting { since: Instant::now(), said: false, reason: String::new() });
        entry.reason = reason;
        Defer
    }

    /// Says in the task's thread, once, why it has waited when it has waited for
    /// `ServeConfig::place_wait_notice` (ten minutes by default) for Nanika to say where its
    /// channel's code is. Nothing is said before that, and nothing a second time.
    pub(super) fn say_if_waited_long(&self, task: &Task) {
        let reason = {
            let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(entry) = waiting.get_mut(&task.id) else { return };
            if entry.said || entry.since.elapsed() < self.config.place_wait_notice {
                return;
            }
            entry.said = true;
            entry.reason.clone()
        };
        self.say(task, &waiting_text(&reason));
    }

    /// Whether the task's own request names its folder (a `repo:` word), as `handle` reads it.
    pub(super) fn request_names_folder(&self, task: &Task) -> bool {
        let source = if task.request.trim().is_empty() { &task.title } else { &task.request };
        let insisted = self.config.triage.as_ref().and_then(|_| nk_triage::insist(source));
        parse_request(insisted.map_or(source.as_str(), |(_, rest)| rest)).repo.is_some()
    }

    /// The folder of a task whose request names none. Without `places` that is the settings
    /// map and nothing else. With it, Nanika's answer for the task's channel decides, and it is
    /// believed only when it is whole (see [`Server::locate_by_nika`]). A task that cannot be
    /// placed yet keeps the reason it waits; one that can is no longer waiting.
    pub(super) fn locate(&self, task: &Task) -> Result<Located, Defer> {
        let found = self.locate_by_nika(task)?;
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner).remove(&task.id);
        Ok(found)
    }

    /// The folder of a task whose request names none. Without `places` that is the settings
    /// map and nothing else. With it, Nanika's answer for the task's channel decides, and it is
    /// believed only when it is whole:
    ///
    /// - a repository and a folder for it: that folder;
    /// - a repository, no folder and a `problem` sentence: this computer has a folder and could
    ///   not look at it. The task waits (`Err(Defer)`) and the log carries the sentence; it is
    ///   not told that there is no folder;
    /// - a repository and no folder, with no problem: `NoFolder`. The settings map is not used;
    /// - a folder and no repository: unreadable, the task waits (`Err(Defer)`);
    /// - neither: Nanika says the channel has no repository, and the settings map is used;
    /// - a `nika` that does not know the `mac` command itself (and only that): remembered for ten
    ///   minutes, and the settings map is used without a word in the thread;
    /// - any other failure of the question, an unknown channel included: the task waits for
    ///   the next poll, as with `nika channels`.
    fn locate_by_nika(&self, task: &Task) -> Result<Located, Defer> {
        if !self.config.places {
            return Ok(self.channel_repo(task)?.map_or(Located::Nothing, Located::Folder));
        }
        let mut machine = self.local_machine();
        // What the settings map's folder is told to be: Nanika said the channel has none, or Nanika
        // could not be asked.
        let mut settings = Source::SettingsUnasked;
        if !self.nika_lacks_mac() {
            match self.nika.once(&mac_where_args(&task.channel_id)).and_then(|out| parse_mac_where(&out)) {
                Ok(found) => {
                    if let Some(m) = found.machine.filter(|m| !m.name.is_empty()) {
                        machine = Some(Named { id: m.id, name: m.name });
                    }
                    let repository = found.repository.filter(|r| !r.name.is_empty() || r.id.is_some());
                    match (repository, found.copy) {
                        (Some(repository), Some(copy)) => {
                            self.remember_place(task, TaskPlace { path: copy.path.clone(), source: Source::Nika, repository: Some(repository), machine });
                            return Ok(Located::Folder(copy.path));
                        }
                        (Some(repository), None) => {
                            let name = if repository.name.is_empty() { "the channel's repository".to_string() } else { repository.name };
                            if let Some(problem) = found.problem.filter(|p| !p.trim().is_empty()) {
                                let problem = self.nika.cli.redact(problem.trim());
                                self.note(&cleaned!("nika mac where: this Mac has a folder for {name} and could not look at it: {problem}; the task waits"));
                                return Err(self.defer(task, format!("this Mac has a folder for {name} and could not look at it: {problem}")));
                            }
                            return Ok(Located::NoFolder(name));
                        }
                        (None, Some(_)) => {
                            self.note(&clean("nika mac where gave a folder but no repository, which is not believed; the task waits"));
                            return Err(self.defer(task, "Nanika gave a folder for the channel but no repository, which is not believed".to_string()));
                        }
                        (None, None) => settings = Source::Settings,
                    }
                }
                Err(fault) if fault.kind == FaultKind::Cancelled => return Err(Defer),
                Err(fault) if lacks_mac(&fault.message) => {
                    self.mark_no_mac();
                    self.note(&clean("this `nika` program has no `mac` command, so the channel's repository is read from the settings only (asked again in a while)"));
                }
                Err(fault) => {
                    let why = self.nika.cli.redact(&fault.message);
                    self.note(&cleaned!("nika mac where failed: {why}"));
                    return Err(self.defer(task, format!("`nika mac where` failed: {why}")));
                }
            }
        }
        match self.channel_repo(task)? {
            Some(path) => {
                self.remember_place(task, TaskPlace { path: path.clone(), source: settings, repository: None, machine });
                Ok(Located::Folder(path))
            }
            None => Ok(Located::Nothing),
        }
    }

    /// Remembers that the task's folder was named in its request.
    pub(super) fn remember_requested(&self, task: &Task, path: &Path) {
        if self.config.places {
            self.remember_place(task, TaskPlace { path: path.to_path_buf(), source: Source::Request, repository: None, machine: self.local_machine() });
        }
    }

    /// What is known about where the task's work happens. After a restart the table is empty,
    /// so the folder is looked for again the same way a new request would. (A plan saved before a
    /// restart for another folder than that is not carried on at all: see `carry_planning`.)
    pub(super) fn task_place(&self, task: &Task, path: &Path) -> Option<TaskPlace> {
        if !self.config.places {
            return None;
        }
        let known = self.places.lock().unwrap_or_else(PoisonError::into_inner).get(&task.id).cloned();
        if let Some(place) = known.filter(|place| place.path == path) {
            return Some(place);
        }
        if let Ok(Located::Folder(found)) = self.locate(task)
            && found == path
        {
            return self.places.lock().unwrap_or_else(PoisonError::into_inner).get(&task.id).cloned();
        }
        let place = TaskPlace { path: path.to_path_buf(), source: Source::Request, repository: None, machine: self.local_machine() };
        self.remember_place(task, place.clone());
        Some(place)
    }

    /// The branch a mission with no base starts from when Nanika named the repository: its
    /// default branch.
    pub(super) fn default_branch(&self, task: &Task, path: &Path) -> Option<String> {
        self.task_place(task, path)?.default_branch().map(str::to_string)
    }

    /// The plan's second sentence (and the divergence warning, when there is one), from what
    /// this computer knows now with no fetch. `Ok(None)` when places are off or git cannot say, and
    /// the plan says what it always said. The commit the plan names is kept in memory for the
    /// check that the run starts from it, and, when the loop carries tasks over restarts, written
    /// into the task's carried state too, so a plan approved after a restart is still checked.
    ///
    /// The start an earlier plan of the task named is forgotten in memory first. In the state file
    /// it goes with the plan that named it, in the very write that spends or replaces that plan
    /// (see `plan_until_approved`), so a plan whose start cannot be looked up has none, and a
    /// restart never gives it the old plan's commit (which would announce a correction that is not
    /// one). A state file that cannot be written is an `Err`, which stops the planning: it is
    /// never logged and passed over, because a start that was not written down would be believed
    /// after a restart as the old one, or not at all.
    pub(super) fn plan_where(&self, task: &Task, path: &Path, base: Option<&str>) -> Outcome<Option<PlanWhere>> {
        if !self.config.places {
            return Ok(None);
        }
        self.planned.lock().unwrap_or_else(PoisonError::into_inner).remove(&task.id);
        let Some(place) = self.task_place(task, path) else { return Ok(None) };
        let Ok(point) = nk_git::start_point(path, base) else {
            // Git cannot say where the run would start: the plan has no start of its own. A plan
            // shown again after a restart must not keep the one it was shown with before.
            if self.carry() {
                self.state.update_carry(&task.id, |carry| carry.plan_start = None)?;
            }
            return Ok(None);
        };
        self.planned.lock().unwrap_or_else(PoisonError::into_inner).insert(task.id.clone(), point.commit.clone());
        if self.carry() {
            let commit = point.commit.clone();
            self.state.update_carry(&task.id, |carry| carry.plan_start = Some(commit))?;
        }
        let start = Start { commit: &point.commit, base_ref: point.base_ref.as_deref(), target: point.target.as_deref() };
        let machine = place.machine.as_ref().map(|m| m.name.as_str());
        Ok(Some(PlanWhere { sentence: where_sentence(&place, &start, machine), warning: point.warning }))
    }

    /// Takes back, after a restart, the commit a saved plan named, so that the run it leads to is
    /// checked against it like any other.
    pub(super) fn restore_planned_start(&self, task: &Task, commit: &str) {
        self.planned.lock().unwrap_or_else(PoisonError::into_inner).insert(task.id.clone(), commit.to_string());
    }

    /// What a runner is told about the task's place.
    pub(super) fn run_place(&self, task: &Task) -> RunPlace {
        let known = self.places.lock().unwrap_or_else(PoisonError::into_inner).get(&task.id).cloned();
        match known {
            Some(place) => RunPlace { repository: place.repository_named(), machine: place.machine.clone() },
            None => RunPlace { repository: None, machine: self.local_machine() },
        }
    }

    /// The commit the plan said the run would start from, once, for the check that the start
    /// did not move.
    pub(super) fn take_planned_start(&self, task: &Task) -> Option<String> {
        self.planned.lock().unwrap_or_else(PoisonError::into_inner).remove(&task.id)
    }

    /// Forgets what was kept for a task that is over.
    pub(super) fn forget_place(&self, task: &Task) {
        self.forget_place_of(&task.id);
    }

    /// [`Server::forget_place`] for a task known only by its id (Nanika no longer lists it).
    pub(super) fn forget_place_of(&self, task: &str) {
        self.places.lock().unwrap_or_else(PoisonError::into_inner).remove(task);
        self.planned.lock().unwrap_or_else(PoisonError::into_inner).remove(task);
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner).remove(task);
    }

    /// Tells Nanika which folders this computer keeps (`nika mac sync`). Called once when the loop
    /// starts and after each run ends. A `nika` without the command is ignored after one log
    /// line; any other failure is a log line and nothing more.
    pub(crate) fn mac_sync(&self) {
        if !self.config.places || self.no_sync.load(Ordering::Relaxed) {
            return;
        }
        match self.nika.once(&mac_sync_args()) {
            Ok(_) => {}
            Err(fault) if fault.kind == FaultKind::Cancelled => {}
            Err(fault) if lacks_mac(&fault.message) => {
                if !self.no_sync.swap(true, Ordering::Relaxed) {
                    self.note(&clean("this `nika` program has no `mac sync` command, so it is not called again"));
                }
            }
            Err(fault) => self.note(&cleaned!("nika mac sync failed: {}", self.nika.cli.redact(&fault.message))),
        }
    }
}
