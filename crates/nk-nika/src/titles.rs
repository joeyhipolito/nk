//! The title Nanika is given for a question, which says which work it is about.
//!
//! The title is also the banner ("nk has a question" over the title) and the row in Needs you, so five waiting
//! questions are told apart by their titles. The engine's own title ("Phase four has reached the budget") stays
//! the engine's: its log, its thread lines and what reads how a title ends keep it. The name of the work is put
//! in front only where a question is handed to Nanika, and one function makes the name ([`work_name`]).

use nk_core::env::{Clean, clean};

/// Nanika refuses a question whose title is longer than this many characters.
pub const MAX_APPROVAL_TITLE_CHARS: usize = 200;

/// The longest name of a work, in characters, as a title carries it.
pub const NAME_MAX_CHARS: usize = 60;

/// The name of a work: the planner's title for it on one line (every run of white space is one space), cleaned
/// before it is cut, and cut to [`NAME_MAX_CHARS`] characters ending in `…` when it was longer.
pub fn work_name(raw: &str) -> Clean {
    let one_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    clean(&one_line).clip(NAME_MAX_CHARS)
}

/// `{before}{name}{after}`, with the name made by [`work_name`] and cut further, when the whole would pass
/// [`MAX_APPROVAL_TITLE_CHARS`]: the name is cut, never the rest. `None` when there is no name, or when so little room
/// is left that no name fits (the caller keeps the engine's own title then).
pub fn title_around(raw_name: &str, before: &str, after: &str) -> Option<Clean> {
    let name = work_name(raw_name);
    if name.is_empty() {
        return None;
    }
    let fixed = before.chars().count() + after.chars().count();
    let room = MAX_APPROVAL_TITLE_CHARS.saturating_sub(fixed);
    // A name of one character is the mark of a cut and nothing else: not a name.
    if room < 2 {
        return None;
    }
    let name = name.clip(room.min(NAME_MAX_CHARS));
    let whole = Clean::join(&[clean(before), name, clean(after)], "");
    (whole.chars().count() <= MAX_APPROVAL_TITLE_CHARS).then_some(whole)
}

/// The engine's `title` with the work's name in front: `"Add the parser": Phase four has reached the budget`. With no
/// name that fits it is the title as it is.
pub fn named_title(raw_name: &str, title: &str) -> Clean {
    title_around(raw_name, "\"", &format!("\": {title}")).unwrap_or_else(|| clean(title))
}

/// Whether `found`, a title read back from Nanika, is the title the engine made (`title`) or that title with a name in
/// front ([`named_title`]), whatever the name was. A question asked before names were put in front is found by the one,
/// a question asked after by the other.
pub fn is_named_title(found: &str, title: &str) -> bool {
    found == title || is_around(found, "\"", &format!("\": {title}"))
}

/// Whether `found` is `{before}{a name}{after}` for some name (see [`title_around`]): it begins and ends as the title
/// does, with at least one character between, and the two ends do not share a character.
pub fn is_around(found: &str, before: &str, after: &str) -> bool {
    found.len() > before.len() + after.len() && found.starts_with(before) && found.ends_with(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_line_and_is_cut_at_sixty_characters() {
        assert_eq!(work_name("Append zeta to README"), "Append zeta to README");
        assert_eq!(work_name("  Append\n  zeta \t to\r\nREADME \n"), "Append zeta to README", "one line: every run of white space is one space");
        let sixty = "a".repeat(60);
        assert_eq!(work_name(&sixty), sixty.as_str(), "sixty characters stay whole");
        let sixty_one = "a".repeat(61);
        assert_eq!(work_name(&sixty_one), format!("{}…", "a".repeat(59)), "sixty-one are cut to sixty with the mark");
        assert_eq!(work_name("   \n "), "", "no name is no name");
        let accented = "é".repeat(70);
        assert_eq!(work_name(&accented).chars().count(), 60, "cut by characters, not bytes");
    }

    #[test]
    fn a_name_with_a_password_in_it_is_cleaned_before_it_is_cut() {
        let name = format!("{} https://u:hunter2@host.example/x", "x".repeat(44));
        let said = work_name(&name);
        assert!(!said.contains("hunt"), "{said}");
        assert!(said.chars().count() <= 60, "{said}");
    }

    #[test]
    fn a_title_around_a_name_is_the_three_pieces_to_the_letter() {
        assert_eq!(title_around("Append zeta to README", "Run the plan for \"", "\"?"), Some(clean("Run the plan for \"Append zeta to README\"?")));
        assert_eq!(title_around("Append zeta to README", "Deliver \"", "\"?"), Some(clean("Deliver \"Append zeta to README\"?")));
        assert_eq!(title_around("", "Deliver \"", "\"?"), None, "no name, no title: the caller keeps the engine's");
        assert_eq!(title_around(" \n ", "Deliver \"", "\"?"), None);
    }

    #[test]
    fn a_title_that_would_pass_two_hundred_has_a_shorter_name_and_the_rest_whole() {
        let after = format!("\"?{}", "z".repeat(150));
        let said = title_around(&"n".repeat(60), "Run \"", &after).unwrap_or_else(|| panic!("a name fits"));
        assert!(said.chars().count() <= MAX_APPROVAL_TITLE_CHARS, "{said}");
        assert_eq!(said.chars().count(), MAX_APPROVAL_TITLE_CHARS, "the name takes the room that is left: {said}");
        assert!(said.starts_with("Run \"nnn") && said.contains("…\"?"), "{said}");
        assert!(said.ends_with(&"z".repeat(150)), "the rest is whole: {said}");
        // No room for a name at all: none is made, whatever the name.
        let all = "q".repeat(199);
        assert_eq!(title_around("a name", "", &all), None);
        assert_eq!(title_around("a name", "", &"q".repeat(250)), None);
        // Exactly 200 with a whole name: nothing is cut.
        let fits = title_around("abcdef", "", &"q".repeat(194)).unwrap_or_else(|| panic!("a name fits"));
        assert_eq!(fits.chars().count(), 200);
        assert!(fits.starts_with("abcdef"), "{fits}");
    }

    #[test]
    fn the_engines_title_gets_the_name_in_front_and_keeps_every_word_of_itself() {
        assert_eq!(named_title("Append zeta to README", "Phase append-zeta has reached the budget"), "\"Append zeta to README\": Phase append-zeta has reached the budget");
        assert_eq!(named_title("Append zeta to README", "Carry on or drop it?"), "\"Append zeta to README\": Carry on or drop it?");
        assert_eq!(named_title("", "Carry on or drop it?"), "Carry on or drop it?", "no name: the engine's own title");
        let long = format!("Phase {} has stopped", "p".repeat(170));
        let said = named_title(&"n".repeat(60), &long);
        assert!(said.chars().count() <= MAX_APPROVAL_TITLE_CHARS, "{said}");
        assert!(said.ends_with(&format!("\": {long}")), "the engine's own title stays whole: {said}");
        let no_room = "t".repeat(200);
        assert_eq!(named_title("a name", &no_room), no_room.as_str(), "a title that fills the limit by itself is not given a name");
    }

    #[test]
    fn a_question_is_known_by_the_title_it_had_before_and_by_the_title_with_a_name() {
        let title = "Carry on or drop it?";
        assert!(is_named_title(title, title), "the title the engine made");
        assert!(is_named_title("\"Append zeta to README\": Carry on or drop it?", title), "with a name");
        assert!(is_named_title("\"a \"quoted\" name\": Carry on or drop it?", title), "a name that has quotes in it");
        assert!(!is_named_title("\"\": Carry on or drop it?", title), "a name is there or it is not the form");
        assert!(!is_named_title("Append zeta: Carry on or drop it?", title), "the form has quotes round the name");
        assert!(!is_named_title("\"x\": Deliver this change?", title), "another title");
        assert!(!is_named_title("Carry on or drop it? (again)", title));
        assert!(!is_named_title("", title));
    }

    #[test]
    fn a_title_made_around_a_name_is_known_again_whatever_the_name() {
        assert!(is_around("Run the plan for \"Append zeta\"?", "Run the plan for \"", "\"?"));
        assert!(is_around("Run the plan for \"Add the \"parser\"\"?", "Run the plan for \"", "\"?"));
        assert!(!is_around("Run the plan for \"\"?", "Run the plan for \"", "\"?"), "no name");
        assert!(!is_around("Run the plan for \"x\"", "Run the plan for \"", "\"?"), "the end is missing");
        assert!(!is_around("Run this plan?", "Run the plan for \"", "\"?"));
        assert!(!is_around("Run the plan for \"?", "Run the plan for \"", "\"?"), "the pieces must not share a quote mark");
    }
}
