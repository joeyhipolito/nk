//! The certain cases, decided with no process and no time.
//!
//! The rules say `Chat`, or `App` for a short request that is plainly about the Nanika app's own
//! settings (see the `app` module). They never say `Work` or `Question` and never guess:
//! anything not certain is `None` and goes to the model. A chat message with a code block, a
//! path, a URL or more than six words is never decided here.

use crate::{By, Kind, Triage};
use std::time::Instant;

/// The most words a message may have and still be decided as chat by the rules.
const MAX_WORDS: usize = 6;

/// What a chat phrase is, which picks the fixed reply.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Greeting,
    Thanks,
    Ack,
}

impl Sort {
    fn reply(self) -> &'static str {
        match self {
            Sort::Greeting => "Hey! Tell me what you want done.",
            Sort::Thanks => "You're welcome.",
            Sort::Ack => "Okay. Tell me what you want done when you're ready.",
        }
    }
}

/// What is said to a message with nothing in it.
const BLANK_REPLY: &str = "I'm here. Tell me what you want done.";

/// The phrases that are certainly chat, lowercase, words separated by one space.
const PHRASES: &[(&str, Sort)] = &[
    ("yow", Sort::Greeting),
    ("yo", Sort::Greeting),
    ("hi", Sort::Greeting),
    ("hello", Sort::Greeting),
    ("hey", Sort::Greeting),
    ("hiya", Sort::Greeting),
    ("heya", Sort::Greeting),
    ("howdy", Sort::Greeting),
    ("sup", Sort::Greeting),
    ("wassup", Sort::Greeting),
    ("whats up", Sort::Greeting),
    ("what's up", Sort::Greeting),
    ("hola", Sort::Greeting),
    ("kumusta", Sort::Greeting),
    ("musta", Sort::Greeting),
    ("gm", Sort::Greeting),
    ("good morning", Sort::Greeting),
    ("good afternoon", Sort::Greeting),
    ("good evening", Sort::Greeting),
    ("good night", Sort::Greeting),
    ("thanks", Sort::Thanks),
    ("thank you", Sort::Thanks),
    ("thank u", Sort::Thanks),
    ("thx", Sort::Thanks),
    ("tnx", Sort::Thanks),
    ("ty", Sort::Thanks),
    ("tysm", Sort::Thanks),
    ("cheers", Sort::Thanks),
    ("salamat", Sort::Thanks),
    ("many thanks", Sort::Thanks),
    ("appreciated", Sort::Thanks),
    ("appreciate it", Sort::Thanks),
    ("ok", Sort::Ack),
    ("okay", Sort::Ack),
    ("okie", Sort::Ack),
    ("k", Sort::Ack),
    ("kk", Sort::Ack),
    ("nice", Sort::Ack),
    ("cool", Sort::Ack),
    ("great", Sort::Ack),
    ("awesome", Sort::Ack),
    ("perfect", Sort::Ack),
    ("noted", Sort::Ack),
    ("alright", Sort::Ack),
    ("wow", Sort::Ack),
    ("got it", Sort::Ack),
    ("gotcha", Sort::Ack),
    ("sounds good", Sort::Ack),
    ("will do", Sort::Ack),
    ("makes sense", Sort::Ack),
    ("all good", Sort::Ack),
    ("no problem", Sort::Ack),
    ("no worries", Sort::Ack),
    ("lol", Sort::Ack),
    ("lmao", Sort::Ack),
    ("haha", Sort::Ack),
    ("hahaha", Sort::Ack),
    ("heh", Sort::Ack),
];

/// Words that may sit next to a phrase without changing what it means (`hi there`,
/// `thanks so much`, `hey team`). A bare word that is not here is not taken for a name:
/// `ok build` is a request, not an acknowledgement. Names are written as `@mentions`.
const FILLERS: &[&str] = &[
    "there", "all", "everyone", "everybody", "team", "guys", "folks", "again", "much", "so", "very", "a", "lot", "man", "mate", "bro", "boss", "chief",
    "buddy", "friend",
];

/// The message with every leading `@name` (and the `:` or `,` after it) taken off.
pub fn strip_mention(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(after_at) = rest.strip_prefix('@') {
        let name_len = after_at.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')).unwrap_or(after_at.len());
        if name_len == 0 {
            break;
        }
        rest = after_at[name_len..].trim_start_matches(|c: char| c.is_whitespace() || c == ':' || c == ',' || c == ';');
    }
    rest.trim()
}

/// A person's way of skipping the triage: after the mention, `do:` or `plan:` means work and
/// `ask:` means a question. Returns the kind and the message without that word. The match is
/// not case sensitive.
pub fn insist(text: &str) -> Option<(Kind, &str)> {
    let rest = strip_mention(text);
    for (word, kind) in [("do:", Kind::Work), ("plan:", Kind::Work), ("ask:", Kind::Question)] {
        if rest.len() >= word.len() && rest.is_char_boundary(word.len()) && rest[..word.len()].eq_ignore_ascii_case(word) {
            return Some((kind, rest[word.len()..].trim()));
        }
    }
    None
}

/// Decides the cases that are certain, or says `None`. Pure: no process is started.
///
/// After the leading `@name` is taken off, these are chat: an empty message, a message of only
/// emoji or punctuation, and a greeting, thanks or acknowledgement from a fixed short list in
/// any case, alone or with punctuation, an `@mention` or a filler word (`hi there`). A message
/// with a code block, a path, a URL or more than six words is never decided as chat here, so
/// `hi, can you fix the build?` goes to the model.
///
/// A short request that is plainly about the Nanika app's own setting (`set theme to light`,
/// `turn off notifications`, `use the desk layout`, `open settings`) is `App`, with the button
/// that does it. A message with any word the rules do not know in it (`add`, `fix`,
/// `shop.example`, `darker`) is not decided, and goes on as work.
pub fn rules(text: &str) -> Option<Triage> {
    let started = Instant::now();
    let message = strip_mention(text);
    match chat_reply(message) {
        Some(reply) => Some(Triage { kind: Kind::Chat, size: None, reply: Some(reply.to_string()), action: None, by: By::Rules, note: None, elapsed: started.elapsed(), usage: None }),
        None => crate::app::app_request(message),
    }
}

/// The fixed reply when `message` (a mention already taken off) is certainly chat.
fn chat_reply(message: &str) -> Option<&'static str> {
    if message.is_empty() {
        return Some(BLANK_REPLY);
    }
    if message.contains('`') {
        return None;
    }
    if !message.chars().any(char::is_alphanumeric) {
        return Some(BLANK_REPLY);
    }
    let words: Vec<&str> = message.split_whitespace().collect();
    if words.len() > MAX_WORDS || words.iter().any(|w| looks_like_path_or_url(w)) {
        return None;
    }
    let cleaned: Vec<String> = words.iter().filter(|w| !w.starts_with('@')).filter_map(|w| clean(w)).collect();
    sort_of(&cleaned).map(Sort::reply)
}

/// Whether a word is a URL or a path.
fn looks_like_path_or_url(word: &str) -> bool {
    word.contains("://") || word.starts_with("www.") || word.contains('/') || word.contains('\\') || word.starts_with('~')
}

/// A word in lowercase with everything but letters, digits and apostrophes taken off.
/// `None` when nothing is left (an emoji or a mark).
fn clean(word: &str) -> Option<String> {
    let kept: String = word
        .chars()
        .map(|c| if c == '\u{2019}' { '\'' } else { c })
        .filter(|c| c.is_alphanumeric() || *c == '\'')
        .flat_map(char::to_lowercase)
        .collect();
    let kept = kept.trim_matches('\'').to_string();
    if kept.is_empty() { None } else { Some(kept) }
}

/// Reads the words as a run of chat phrases and fillers. `None` unless there is at least one
/// phrase and nothing else. When several kinds are mixed (`ok thanks`), thanks wins over a
/// greeting, which wins over an acknowledgement.
fn sort_of(words: &[String]) -> Option<Sort> {
    let mut found: Vec<Sort> = Vec::new();
    let mut at = 0;
    'next: while at < words.len() {
        for len in (1..=3).rev() {
            let Some(chunk) = words.get(at..at + len) else { continue };
            let phrase = chunk.join(" ");
            if let Some((_, sort)) = PHRASES.iter().find(|(p, _)| *p == phrase) {
                found.push(*sort);
                at += len;
                continue 'next;
            }
        }
        if FILLERS.contains(&words[at].as_str()) {
            at += 1;
            continue;
        }
        return None;
    }
    [Sort::Thanks, Sort::Greeting, Sort::Ack].into_iter().find(|sort| found.contains(sort))
}
