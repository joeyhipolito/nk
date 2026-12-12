//! The queue a person can see.
//!
//! When the loop keeps more than one run in motion (`runs_at_once` above 1) the top of its screen, which is what Nanika shows for the
//! agent, lists in this order, one line each and by title: the runs in motion (`In motion, 2 of 2: ...`), the approved plans that
//! wait with what each waits for (a free place, room on this Mac, the release of the hold), the runs at rest waiting for an answer, and
//! the plans waiting for a yes. At most [`MOST_LINES`] lines; what does not fit is counted (`and 3 more`). The screen is rewritten
//! when the lines change and not before (`Screen::set_queue`).
//!
//! With one run at a time nothing is listed: the screen, the note and the log are what they were.

use super::motion::Waits;
use super::plans::waits_for_answer;
use super::rest::{resting, waits_for_answer as asked_waits};
use super::{Server, names};
use crate::state::Entry;
use nk_core::env::{Clean, clean};
use nk_core::cleaned;

/// The most lines of the queue on the screen.
pub(crate) const MOST_LINES: usize = 12;

/// The longest a title is on a line.
const TITLE_MAX: usize = 60;

/// What a line of the queue is made of: where in the order it stands, and the words.
fn line(words: String) -> Clean {
    cleaned!("{}", clean(&words).clip(200))
}

/// The lines of the queue: the items cut to [`MOST_LINES`] lines, the rest counted in the last one.
pub(crate) fn fit(mut items: Vec<Clean>) -> Vec<Clean> {
    if items.len() <= MOST_LINES {
        return items;
    }
    let more = items.len() - (MOST_LINES - 1);
    items.truncate(MOST_LINES - 1);
    items.push(cleaned!("and {more} more"));
    items
}

impl Server<'_> {
    /// Puts the queue on the agent's screen. Nothing at all with one run at a time.
    pub(super) fn show_queue(&self) {
        if self.places() < 2 {
            return;
        }
        let lines = self.queue_lines();
        self.screen.set_queue(lines);
    }

    /// What a task is called in the queue: the plan's own title, else the task's title in Nanika, else its id.
    fn queue_title(&self, id: &str, entry: Option<&Entry>, listing: &[crate::nika::Task]) -> String {
        let name = entry.map(names::entry_name).filter(|name| !name.trim().is_empty());
        let title = name.or_else(|| listing.iter().find(|task| task.id == id).map(|task| task.title.clone()).filter(|title| !title.trim().is_empty()));
        clean(&title.unwrap_or_else(|| id.to_string())).clip(TITLE_MAX).to_string()
    }

    /// The lines of the queue, in the order the screen shows them (see the top of this file).
    pub(super) fn queue_lines(&self) -> Vec<Clean> {
        let Ok(all) = self.state.all() else { return Vec::new() };
        let listing = self.motion.listing.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let created = |id: &str| listing.iter().find(|task| task.id == id).map_or(0, |task| task.created_at);
        let entry_of = |id: &str| all.iter().find(|(own, _)| own == id).map(|(_, entry)| entry);
        let places = self.places();
        let going = self.going();
        let mut items: Vec<Clean> = Vec::new();

        // The runs in motion.
        for run in &going {
            let title = self.queue_title(&run.task, entry_of(&run.task), &listing);
            items.push(line(format!("In motion, {} of {places}: {title}", going.len())));
        }

        // Everything that waits for a place, in the order it became ready (approved plans, runs carried on, runs at rest that were
        // answered, paused runs that may go on), with what each waits for. The Mac is not read here: only what a start beside another
        // run read at this turn is used.
        let held = matches!(self.known(false), super::hold::Known::Hold(record) if record.on);
        let free = places.saturating_sub(going.len());
        let room = self.room_read_this_turn();
        for (at, ready) in self.ready_line().iter().enumerate() {
            let title = self.queue_title(&ready.task, entry_of(&ready.task), &listing);
            let waits = if held {
                "waits for the release of the hold".to_string()
            } else if at >= free {
                format!("waits for a free place ({}, {})", crate::text::runs_going_words(going.len()), crate::text::plans_before_words(at))
            } else if let Some(why) = &room {
                format!("waits for room on this Mac ({why})")
            } else {
                "starts at the next turn".to_string()
            };
            let heading = match ready.kind {
                Waits::Approved => "Approved",
                Waits::CarriedOn => "Carried on",
                Waits::Answered => "At rest, answered",
                Waits::Paused => "Paused",
            };
            items.push(line(format!("{heading}, {waits}: {title}")));
        }

        // The runs at rest that wait for an answer.
        for (id, entry) in &all {
            if let Some((_, asked)) = resting(entry)
                && asked_waits(asked)
            {
                let title = self.queue_title(id, Some(entry), &listing);
                items.push(line(format!("At rest, waiting for an answer to \"{}\": {title}", clean(&asked.title).clip(TITLE_MAX))));
            }
        }

        // The plans that wait for a yes, in the order the tasks were asked for.
        let mut asking: Vec<(u64, &String, &Entry)> = all.iter().filter(|(_, entry)| waits_for_answer(entry)).map(|(id, entry)| (created(id), id, entry)).collect();
        asking.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        for (_, id, entry) in asking {
            let title = self.queue_title(id, Some(entry), &listing);
            items.push(line(format!("Waiting for a yes: {title}")));
        }
        fit(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_in_motion_the_queue_is_at_most_twelve_lines_and_the_rest_is_counted() {
        let items: Vec<Clean> = (1..=12).map(|n| clean(&format!("line {n}"))).collect();
        assert_eq!(fit(items.clone()).len(), 12, "twelve fit");
        let fifteen: Vec<Clean> = (1..=15).map(|n| clean(&format!("line {n}"))).collect();
        let shown = fit(fifteen);
        assert_eq!(shown.len(), 12);
        assert_eq!(shown[10], "line 11");
        assert_eq!(shown[11], "and 4 more", "the four that did not fit are counted");
        assert!(fit(Vec::new()).is_empty());
    }
}
