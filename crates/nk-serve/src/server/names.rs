//! The titles Nanika is given for the questions the loop puts.
//!
//! A question's title is also the banner a person sees and the row in Needs you, so each says which work it is about:
//!
//! - the plan: `Run the plan for "{name}"?`
//! - the delivery: `Deliver "{name}"?`
//! - every other question (a run's own, and the hold's "Carry on or drop it?"): `"{name}": {the title it has in the engine}`
//!
//! `{name}` is the plan's own title (the mission's `title:`, which the planner wrote), made by one function, in `nk-crew`
//! (`titles::work_name`): one line, cut to 60 characters, and cut further when the whole title would pass what Nanika accepts.
//!
//! **The engine's own titles do not change.** The log, `kind_of`, the statistics, the entry's copy of a question and the thread's
//! lines that quote a title keep them; the name is put in front only where a question is handed to Nanika. So a question that is
//! looked for by its title is looked for under both, because one asked before names were added has the title the engine made, and
//! one asked after it has the name in front.

use super::APPROVAL_TITLE;
use super::delivery::DELIVER_TITLE;
use crate::state::Entry;
use nk_core::env::{Clean, clean};
use nk_nika::titles;

/// Where the title of the plan's question begins and ends.
const PLAN_BEFORE: &str = "Run the plan for \"";
const PLAN_AFTER: &str = "\"?";

/// Where the title of the delivery question begins and ends.
const DELIVERY_BEFORE: &str = "Deliver \"";
const DELIVERY_AFTER: &str = "\"?";

/// The name of the work a task's plan is for: the plan's title as the planner wrote it, or empty when the entry has no plan.
pub(crate) fn entry_name(entry: &Entry) -> String {
    entry.carry.as_ref().and_then(|carry| carry.plan.as_ref()).map(|saved| saved.spec.title.clone()).unwrap_or_default()
}

/// The title of the question about a plan: `Run the plan for "{name}"?`. With no name, the title it had before names were added.
pub(crate) fn plan_title(name: &str) -> Clean {
    titles::title_around(name, PLAN_BEFORE, PLAN_AFTER).unwrap_or_else(|| clean(APPROVAL_TITLE))
}

/// Whether a title read back from Nanika is the plan question's, under the name of any plan or under the title it had before.
pub(crate) fn is_plan_title(found: &str) -> bool {
    found == APPROVAL_TITLE || titles::is_around(found, PLAN_BEFORE, PLAN_AFTER)
}

/// The title of the delivery question: `Deliver "{name}"?`. With no name, the title it had before names were added.
pub(crate) fn delivery_title(name: &str) -> Clean {
    titles::title_around(name, DELIVERY_BEFORE, DELIVERY_AFTER).unwrap_or_else(|| clean(DELIVER_TITLE))
}

/// Whether a title read back from Nanika is a delivery question's. Not used to find one (the loop keeps the id of the delivery
/// question and looks for it by that): it says in words what the two forms are.
#[cfg(test)]
pub(crate) fn is_delivery_title(found: &str) -> bool {
    found == DELIVER_TITLE || titles::is_around(found, DELIVERY_BEFORE, DELIVERY_AFTER)
}

/// The title Nanika is given for a question of the engine's (`title`) about the work `name`: `"{name}": {title}`, or the title as
/// it is when there is no name.
pub(crate) fn named(name: &str, title: &str) -> Clean {
    titles::named_title(name, title)
}

/// Whether a title read back from Nanika is the engine's `title`, as it was asked before names were added or with a name in front.
pub(crate) fn is_titled(found: &str, title: &str) -> bool {
    titles::is_named_title(found, title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Carry, SavedPlan};
    use nk_core::MissionSpec;

    #[test]
    fn the_plan_question_and_the_delivery_question_say_which_work_they_are_about() {
        assert_eq!(plan_title("Append zeta to README"), "Run the plan for \"Append zeta to README\"?");
        assert_eq!(delivery_title("Append zeta to README"), "Deliver \"Append zeta to README\"?");
        assert_eq!(named("Append zeta to README", "Phase build has reached the budget"), "\"Append zeta to README\": Phase build has reached the budget");
        assert_eq!(named("Append zeta to README", "Carry on or drop it?"), "\"Append zeta to README\": Carry on or drop it?");
    }

    #[test]
    fn with_no_name_a_question_has_the_title_it_had_before() {
        assert_eq!(plan_title(""), "Run this plan?");
        assert_eq!(plan_title("  \n  "), "Run this plan?");
        assert_eq!(delivery_title(""), "Deliver this change?");
        assert_eq!(named("", "Carry on or drop it?"), "Carry on or drop it?");
    }

    #[test]
    fn a_name_is_one_line_cut_at_sixty_and_cut_further_before_the_rest_is_when_the_title_would_pass_two_hundred() {
        let long = format!("Add a parser\nfor {}", "very ".repeat(30));
        let said = plan_title(&long);
        assert_eq!(said.chars().count(), 18 + 59 + 1 + 2, "{said}");
        assert!(said.starts_with("Run the plan for \"Add a parser for very very") && said.ends_with("…\"?"), "{said}");
        assert!(!said.contains('\n'));
        // A title of the engine's that takes nearly all the room: the name is what is cut.
        let engines = format!("Phase {} has stopped", "p".repeat(150));
        let said = named(&"n".repeat(60), &engines);
        assert!(said.chars().count() <= 200, "{said}");
        assert!(said.ends_with(&format!("\": {engines}")), "the engine's title is whole: {said}");
        assert!(said.starts_with("\"nnn"), "{said}");
    }

    #[test]
    fn the_plans_and_the_deliverys_titles_are_known_again_under_either_form() {
        assert!(is_plan_title("Run this plan?"));
        assert!(is_plan_title("Run the plan for \"Append zeta to README\"?"));
        assert!(is_plan_title("Run the plan for \"A \"quoted\" name\"?"));
        assert!(!is_plan_title("Run the plan for \"\"?"));
        assert!(!is_plan_title("Deliver \"x\"?"));
        assert!(!is_plan_title("\"x\": Carry on or drop it?"));
        assert!(is_delivery_title("Deliver this change?"));
        assert!(is_delivery_title("Deliver \"Append zeta to README\"?"));
        assert!(!is_delivery_title("Run the plan for \"x\"?"));
        assert!(is_titled("Carry on or drop it?", "Carry on or drop it?"));
        assert!(is_titled("\"Add the parser\": Carry on or drop it?", "Carry on or drop it?"));
        assert!(!is_titled("\"Add the parser\": Another question", "Carry on or drop it?"));
    }

    #[test]
    fn the_name_of_a_work_is_the_title_of_the_plan_the_entry_keeps() {
        let spec = MissionSpec { title: "Append zeta to README".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
        let saved = SavedPlan { spec, text: String::new(), concerns: vec![], free_text: true, said: true };
        let entry = Entry { carry: Some(Carry { plan: Some(saved), ..Carry::default() }), ..Entry::default() };
        assert_eq!(entry_name(&entry), "Append zeta to README");
        assert_eq!(entry_name(&Entry::default()), "", "an entry with no plan has no name");
        assert_eq!(entry_name(&Entry { carry: Some(Carry::default()), ..Entry::default() }), "");
    }
}
