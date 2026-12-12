//! Reading a child's output a line at a time without letting one huge line eat memory.

use std::io::{BufRead, BufReader, Read};

/// The longest line kept whole. A longer line is not kept at all (see [`pump_lines`]).
pub(crate) const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Calls `on_line` for each line of `reader`, with the newline kept, until end of
/// input, a read error, or `on_line` returning `false`. Invalid UTF-8 is replaced.
/// A line longer than `cap` bytes is **not passed on at all**: `on_line` is given one short
/// sentence that says how long the line was. A first piece of it would have been cut before any
/// redactor could see the whole line, and a dropped value could have survived in that piece.
pub(crate) fn pump_lines(reader: impl Read, cap: usize, mut on_line: impl FnMut(String) -> bool) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read = (&mut reader).take(cap as u64 + 1).read_until(b'\n', &mut buf);
        match read {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = if buf.len() > cap && buf.last() != Some(&b'\n') {
            let length = buf.len() + skip_rest_of_line(&mut reader);
            too_long(length)
        } else {
            String::from_utf8_lossy(&buf).into_owned()
        };
        if !on_line(line) {
            return;
        }
    }
}

/// What stands in for a line that was too long to keep: its length, and none of its text.
fn too_long(length: usize) -> String {
    format!("[a line of {length} bytes was too long to keep, and none of it is kept]\n")
}

/// Reads and discards up to and including the next newline. Returns how many bytes that was.
fn skip_rest_of_line(reader: &mut impl BufRead) -> usize {
    let mut scratch = Vec::new();
    let mut skipped = 0;
    loop {
        scratch.clear();
        match reader.take(64 * 1024).read_until(b'\n', &mut scratch) {
            Ok(0) | Err(_) => return skipped,
            Ok(n) if scratch.last() == Some(&b'\n') => return skipped + n,
            Ok(n) => skipped += n,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn lines(input: &[u8], cap: usize) -> Vec<String> {
        let mut out = Vec::new();
        pump_lines(Cursor::new(input.to_vec()), cap, |l| {
            out.push(l);
            true
        });
        out
    }

    #[test]
    fn lines_come_out_whole_including_a_last_line_without_newline() {
        assert_eq!(lines(b"a\nbb\nccc", 100), vec!["a\n", "bb\n", "ccc"]);
    }

    #[test]
    fn an_oversized_line_keeps_none_of_its_text_says_how_long_it_was_and_the_next_line_is_still_read() {
        let mut input = b"head-of-a-line-with-a-secret-value-s3cr3tvalue ".to_vec();
        input.extend(vec![b'x'; 1000]);
        input.extend_from_slice(b"\nnext\n");
        let got = lines(&input, 100);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(!got[0].contains("s3cr3tvalue") && !got[0].contains("head-of") && !got[0].contains("xx"), "no raw piece of the line is kept: {:?}", got[0]);
        assert!(got[0].contains("1048"), "it says how long the line was (1048 bytes with its newline): {:?}", got[0]);
        assert_eq!(got[1], "next\n");
    }

    #[test]
    fn an_oversized_last_line_with_no_newline_is_counted_to_the_end() {
        let got = lines(&[b'y'; 5000], 100);
        assert_eq!(got.len(), 1);
        assert!(got[0].contains("5000") && !got[0].contains("yy"), "{:?}", got[0]);
    }

    #[test]
    fn invalid_utf8_is_replaced_not_fatal() {
        let got = lines(b"ok \xff\xfe bytes\n", 100);
        assert!(got[0].contains('\u{fffd}'));
    }
}
