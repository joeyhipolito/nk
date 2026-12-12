//! Delivery after an accepted run: the question in the task's thread, the choices that can
//! work, and what each answer does. Real throwaway git repositories (and a local bare
//! repository as the remote) stand behind a fake `nika` script and a fake `gh`. The planner
//! and the runner are fakes; the run's log is a small hand-made `events.jsonl`.
//!
//! `scene` holds the harness, `cases` the tests and `harness` the tests of the harness.

mod answers;
mod cases;
mod harness;
mod names;
mod scene;
mod summary;
mod words;

impl scene::Scene {
    /// The state the fake `nika` last gave the task: `created`, `working`, `done`, `error`, ...
    pub fn task_state(&self, id: &str) -> String {
        self.read(&format!("state-{id}")).trim().to_string()
    }
}
