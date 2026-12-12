//! Writing down where a run works, just before its workspace is announced.
//!
//! The engine's sink is wrapped in a [`PlacingSink`]. Every event goes through it unchanged;
//! when the one that says the workspace is ready is about to be written, it asks the workspace
//! maker where the start commit came from and where the work is meant to land
//! ([`Workspaces::place`]) and writes one `PlaceRecorded` event with that answer plus what
//! whoever started the run said about the repository and the computer ([`PlaceHint`]), and only
//! then the `WorkspaceReady` event. A log that has a workspace therefore always has its place:
//! there is no moment between the two events in which a crash can lose it. Nothing else in the
//! loop knows about it.
//!
//! A log written before this order existed can have a workspace and no place. When such a run is
//! resumed, the workspace is not made again, so no `WorkspaceReady` goes through the sink; the
//! wrapper is given that workspace instead and writes the place after the first event the resumed
//! run writes (its "resumed after interruption" note). That place is what can be known now and
//! nothing more: a workspace maker that did not make the workspace in this process knows no start
//! and no landing, and `nk deliver` does not guess a branch for such a run.

use nk_core::{
    Event, EventKind, EventSink, Fault, Level, MissionSpec, Named, Outcome, PhaseId, Workspace, WorkspacePlace,
    Workspaces,
};
use std::sync::{Arc, Mutex, PoisonError};

/// What whoever started a run knows about where it is. Both are empty by default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaceHint {
    /// The repository as the team names it, for a run asked for somewhere that names it.
    pub repository: Option<Named>,
    /// The computer the run is on.
    pub machine: Option<Named>,
}

/// An [`EventSink`] that writes the run's place when its workspace is ready.
pub(crate) struct PlacingSink {
    inner: Arc<dyn EventSink>,
    workspaces: Arc<dyn Workspaces>,
    hint: Arc<Mutex<PlaceHint>>,
    /// The mission, from the run's `RunStarted` event.
    spec: Mutex<Option<MissionSpec>>,
    /// Set once a place is in the log (or must not be written again).
    placed: Mutex<bool>,
    /// The workspace of a resumed run whose log has it and has no place: written down after the
    /// next event, once.
    pending: Mutex<Option<Workspace>>,
}

impl PlacingSink {
    /// Wraps `inner`. `spec` is the mission when `RunStarted` is already in the log (a run being
    /// resumed); `placed` says the log already has its place.
    pub(crate) fn wrap(
        inner: Arc<dyn EventSink>,
        workspaces: Arc<dyn Workspaces>,
        hint: Arc<Mutex<PlaceHint>>,
        spec: Option<MissionSpec>,
        placed: bool,
    ) -> Arc<dyn EventSink> {
        Self::wrap_resumed(inner, workspaces, hint, spec, placed, None)
    }

    /// Like [`PlacingSink::wrap`], for a run being resumed: `workspace` is the one its old log
    /// has, if any. When the log has no place either (`placed` is false), the place is written
    /// right after the first event that goes through, which is how a place lost by a log from
    /// before the place was written first is written now.
    pub(crate) fn wrap_resumed(
        inner: Arc<dyn EventSink>,
        workspaces: Arc<dyn Workspaces>,
        hint: Arc<Mutex<PlaceHint>>,
        spec: Option<MissionSpec>,
        placed: bool,
        workspace: Option<Workspace>,
    ) -> Arc<dyn EventSink> {
        let pending = workspace.filter(|_| !placed);
        Arc::new(Self { inner, workspaces, hint, spec: Mutex::new(spec), placed: Mutex::new(placed), pending: Mutex::new(pending) })
    }

    /// Asks where the workspace stands and writes the answer down, once.
    ///
    /// A workspace maker that fails to say is a warning, and the run goes on. A run with
    /// nothing known (no start, no landing, no repository, no computer) writes nothing, and so
    /// does a run with no repository when no computer is known.
    fn record(&self, ws: &Workspace) -> Outcome<()> {
        {
            let mut placed = self.placed.lock().unwrap_or_else(PoisonError::into_inner);
            if std::mem::replace(&mut *placed, true) {
                return Ok(());
            }
        }
        let Some(spec) = self.spec.lock().unwrap_or_else(PoisonError::into_inner).clone() else {
            return Ok(());
        };
        let hint = self.hint.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let place = match self.workspaces.place(ws, &spec) {
            Ok(place) => place,
            Err(fault) => {
                let message = format!("could not tell where this run starts from and lands: {fault}");
                self.inner.emit(None, None, EventKind::Note { level: Level::Warn, message })?;
                WorkspacePlace::default()
            }
        };
        if spec.repo.is_none() && hint.machine.is_none() {
            return Ok(());
        }
        let known = hint.repository.is_some()
            || hint.machine.is_some()
            || place.base_ref.is_some()
            || place.target.is_some()
            || place.target_commit.is_some();
        if !known {
            return Ok(());
        }
        self.inner
            .emit(
                None,
                None,
                EventKind::PlaceRecorded {
                    repository: hint.repository,
                    machine: hint.machine,
                    base_ref: place.base_ref,
                    target: place.target,
                    target_commit: place.target_commit,
                },
            )
            .map(|_| ())
    }
}

impl EventSink for PlacingSink {
    fn emit(&self, phase: Option<&PhaseId>, attempt: Option<u32>, kind: EventKind) -> Outcome<Event> {
        let started = match &kind {
            EventKind::RunStarted { spec, .. } => Some(spec.clone()),
            _ => None,
        };
        let ready = match &kind {
            EventKind::WorkspaceReady { path, branch, base_commit } => {
                Some(Workspace { path: path.clone(), branch: branch.clone(), base_commit: base_commit.clone() })
            }
            _ => None,
        };
        if let Some(ws) = &ready {
            // The place is written before the workspace is announced, so a log that has the
            // workspace always has its place. A workspace made now is the one that counts; the
            // old one is not asked about.
            *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = None;
            self.record(ws).map_err(|fault| Fault::new(fault.kind, fault.message))?;
        }
        let event = self.inner.emit(phase, attempt, kind)?;
        if let Some(spec) = started {
            *self.spec.lock().unwrap_or_else(PoisonError::into_inner) = Some(spec);
        }
        if ready.is_none()
            && let Some(ws) = self.pending.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            // A resumed run whose old log has its workspace and no place. Written after the first
            // event of the resumed run, so the note that it was resumed stays first.
            self.record(&ws).map_err(|fault| Fault::new(fault.kind, fault.message))?;
        }
        Ok(event)
    }
}
