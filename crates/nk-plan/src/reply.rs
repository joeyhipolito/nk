//! Finding the mission file inside the planner's last message.

/// Returns the text of the last closed fenced block in `reply`.
///
/// A fence is a line of three or more backticks (or tildes), optionally followed by a
/// language word. It closes at a line of the same character, at least as long, with nothing
/// else on it. If the reply ends inside an open fence, the reply was most likely cut off, so
/// that is an error rather than a guess. The error text is written to be shown to the planner.
pub(crate) fn last_fenced_block(reply: &str) -> Result<String, String> {
    let mut last: Option<String> = None;
    let mut open: Option<(char, usize, Vec<&str>)> = None;
    for line in reply.lines() {
        match open.take() {
            None => {
                if let Some((ch, len)) = opening_fence(line) {
                    open = Some((ch, len, Vec::new()));
                }
            }
            Some((ch, len, mut body)) => {
                if closes_fence(line, ch, len) {
                    last = Some(body.join("\n"));
                } else {
                    body.push(line);
                    open = Some((ch, len, body));
                }
            }
        }
    }
    if open.is_some() {
        return Err("the last fenced block is never closed; the reply may have been cut off. \
                    Keep the mission file short and end with its closing fence"
            .to_string());
    }
    match last {
        None => Err("the reply has no fenced block; end your message with the whole mission file in one fenced block".to_string()),
        Some(block) if block.trim().is_empty() => Err("the fenced block is empty".to_string()),
        Some(block) => Ok(block),
    }
}

/// `Some((fence character, length))` when `line` opens a fence.
fn opening_fence(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let ch = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let len = trimmed.chars().take_while(|c| *c == ch).count();
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    // A backtick fence's info word may not hold a backtick: that would be inline code.
    if ch == '`' && info.contains('`') {
        return None;
    }
    Some((ch, len))
}

/// True when `line` closes a fence opened with `len` copies of `ch`.
fn closes_fence(line: &str, ch: char, len: usize) -> bool {
    let trimmed = line.trim();
    let count = trimmed.chars().take_while(|c| *c == ch).count();
    count >= len && count == trimmed.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_block_out_of_surrounding_prose() {
        let reply = "Here is the plan.\n\n```markdown\nPHASE: a | OBJECTIVE: x\n```\n\nHope that helps.";
        assert_eq!(last_fenced_block(reply).unwrap(), "PHASE: a | OBJECTIVE: x");
    }

    #[test]
    fn the_last_of_two_blocks_wins() {
        let reply = "```\nfirst\n```\nOn reflection:\n```markdown\nsecond\n```";
        assert_eq!(last_fenced_block(reply).unwrap(), "second");
    }

    #[test]
    fn tilde_fences_work_and_keep_inner_lines_whole() {
        let reply = "~~~\nline one\n\n  indented\n~~~";
        assert_eq!(last_fenced_block(reply).unwrap(), "line one\n\n  indented");
    }

    #[test]
    fn a_longer_fence_can_wrap_a_shorter_one() {
        let reply = "````markdown\nbefore\n```\ninner\n```\nafter\n````";
        assert_eq!(last_fenced_block(reply).unwrap(), "before\n```\ninner\n```\nafter");
    }

    #[test]
    fn a_reply_cut_off_inside_a_fence_is_an_error() {
        let err = last_fenced_block("ok\n```markdown\nPHASE: a | OBJ").unwrap_err();
        assert!(err.contains("never closed"), "{err}");
    }

    #[test]
    fn an_open_fence_after_a_closed_block_is_still_an_error() {
        let err = last_fenced_block("```\nfine\n```\n```\nhalf").unwrap_err();
        assert!(err.contains("never closed"), "{err}");
    }

    #[test]
    fn no_fence_and_empty_fence_are_errors() {
        assert!(last_fenced_block("just words").unwrap_err().contains("no fenced block"));
        assert!(last_fenced_block("```\n\n```").unwrap_err().contains("empty"));
    }

    #[test]
    fn inline_triple_backticks_do_not_open_a_fence() {
        let reply = "use ```code``` inline\n```\nreal\n```";
        assert_eq!(last_fenced_block(reply).unwrap(), "real");
    }
}
