//! Secrets known by their shape.
//!
//! The cleaner takes out the values of the variables it knows. A token that is not in nk's own
//! environment (one a reviewer quotes from `config.py`, one a worker printed after reading it from a
//! file) is not known to it, so this pass takes out what looks like a token whatever its source:
//!
//! - a known prefix followed by enough token characters: `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`,
//!   `github_pat_`, `sk-` (which covers `sk-ant-…` and `sk-proj-…`), `sk_live_`, `sk_test_`,
//!   `rk_live_`, `AKIA`, `xoxb-`, `xoxp-` (and `xoxa-`, `xoxr-`, `xoxs-`), `AIza`, `npm_`; and, added in fix round 1 (review N4),
//!   `glpat-` (GitLab), `dop_v1_` (DigitalOcean), `dp.st.` and `dp.pt.` (Doppler), a JWT (`eyJ…`, what Supabase's service keys are),
//!   `ASIA` (AWS temporary keys), `xapp-` and `xoxe-` (Slack), `hf_`, `pypi-`, `whsec_`, `rk_test_`, `SG.` (SendGrid), `lin_api_`
//!   (Linear) and `shpat_` (Shopify);
//! - a private key block: from `-----BEGIN … PRIVATE KEY-----` (or `… PRIVATE KEY BLOCK-----`, which is how PGP writes it) to its
//!   `-----END …` line, when what lies between is base64 and line breaks only (fix round 1, review W2 and N3: a header followed by
//!   words, a command or a certificate is not a key, and must not hide what is after it).
//!
//! A prefix only counts at the start of a word (the character before it is not a letter or a digit),
//! and it needs a long enough tail, so `risk-free`, `task-force` and `sk-1` are left as they are.
//! A token split in two pieces of a stream is not found by shape (the pieces are cleaned one by one);
//! the values the cleaner knows are still followed across pieces.

use super::MASK;

/// One kind of token: what it starts with, how many token characters must follow, and which
/// characters those are.
struct Shape {
    prefix: &'static str,
    min_tail: usize,
    /// The most tail characters taken (`usize::MAX` for no limit).
    max_tail: usize,
    class: fn(char) -> bool,
}

fn alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}
fn alnum_dash_underscore(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}
fn alnum_underscore(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
fn upper_digit(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}
fn alnum_dash(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-'
}

fn alnum_dash_underscore_dot(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

const SHAPES: [Shape; 32] = [
    Shape { prefix: "github_pat_", min_tail: 22, max_tail: usize::MAX, class: alnum_underscore },
    Shape { prefix: "ghp_", min_tail: 30, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "gho_", min_tail: 30, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "ghu_", min_tail: 30, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "ghs_", min_tail: 30, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "ghr_", min_tail: 30, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "sk_live_", min_tail: 10, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "sk_test_", min_tail: 10, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "rk_live_", min_tail: 10, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "sk-", min_tail: 20, max_tail: usize::MAX, class: alnum_dash_underscore },
    Shape { prefix: "AKIA", min_tail: 16, max_tail: 16, class: upper_digit },
    Shape { prefix: "xoxb-", min_tail: 10, max_tail: usize::MAX, class: alnum_dash },
    Shape { prefix: "xoxp-", min_tail: 10, max_tail: usize::MAX, class: alnum_dash },
    Shape { prefix: "xoxa-", min_tail: 10, max_tail: usize::MAX, class: alnum_dash },
    Shape { prefix: "xoxr-", min_tail: 10, max_tail: usize::MAX, class: alnum_dash },
    Shape { prefix: "AIza", min_tail: 35, max_tail: 35, class: alnum_dash_underscore },
    Shape { prefix: "npm_", min_tail: 36, max_tail: usize::MAX, class: alnum },
    // Fix round 1, review N4: the services the read wall names, and some common ones.
    Shape { prefix: "glpat-", min_tail: 20, max_tail: usize::MAX, class: alnum_dash_underscore },
    Shape { prefix: "dop_v1_", min_tail: 40, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "dp.st.", min_tail: 30, max_tail: usize::MAX, class: alnum_dash_underscore_dot },
    Shape { prefix: "dp.pt.", min_tail: 30, max_tail: usize::MAX, class: alnum_dash_underscore_dot },
    // A JWT: base64url parts joined by dots (`eyJ` is `{"`).
    Shape { prefix: "eyJ", min_tail: 40, max_tail: usize::MAX, class: alnum_dash_underscore_dot },
    Shape { prefix: "ASIA", min_tail: 16, max_tail: 16, class: upper_digit },
    Shape { prefix: "xapp-", min_tail: 10, max_tail: usize::MAX, class: alnum_dash },
    Shape { prefix: "xoxe-", min_tail: 10, max_tail: usize::MAX, class: alnum_dash },
    Shape { prefix: "hf_", min_tail: 30, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "pypi-", min_tail: 50, max_tail: usize::MAX, class: alnum_dash_underscore },
    Shape { prefix: "whsec_", min_tail: 24, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "rk_test_", min_tail: 10, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "SG.", min_tail: 40, max_tail: usize::MAX, class: alnum_dash_underscore_dot },
    Shape { prefix: "lin_api_", min_tail: 30, max_tail: usize::MAX, class: alnum },
    Shape { prefix: "shpat_", min_tail: 30, max_tail: usize::MAX, class: alnum },
];

const KEY_BEGIN: &str = "-----BEGIN ";
/// What a key header ends with: PGP writes `PRIVATE KEY BLOCK`, everything else `PRIVATE KEY`.
const KEY_HEADER_TAILS: [&str; 2] = ["PRIVATE KEY BLOCK-----", "PRIVATE KEY-----"];

/// `text` with every token of a known shape and every private key block replaced by [`MASK`].
pub(super) fn mask_shapes(text: &str) -> String {
    // The quick way out: most text holds none of the starts.
    if !SHAPES.iter().any(|shape| text.contains(shape.prefix)) && !text.contains(KEY_BEGIN) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        if let Some(len) = key_block_len(rest) {
            out.push_str(MASK);
            at += len;
            continue;
        }
        let before_is_word = text[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric());
        if !before_is_word && let Some(len) = token_len(rest) {
            out.push_str(MASK);
            at += len;
            continue;
        }
        let Some(c) = rest.chars().next() else { break };
        out.push(c);
        at += c.len_utf8();
    }
    out
}

/// The length in bytes of the token at the start of `rest`, when one starts there.
fn token_len(rest: &str) -> Option<usize> {
    for shape in &SHAPES {
        let Some(after) = rest.strip_prefix(shape.prefix) else { continue };
        let mut tail = 0usize;
        let mut taken = 0usize;
        for c in after.chars() {
            if taken >= shape.max_tail || !(shape.class)(c) {
                break;
            }
            tail += c.len_utf8();
            taken += 1;
        }
        if taken >= shape.min_tail {
            return Some(shape.prefix.len() + tail);
        }
    }
    None
}

/// The length in bytes of the private key block at the start of `rest`, when one starts there.
///
/// A block is a header (`-----BEGIN [CAPITAL WORDS] PRIVATE KEY-----`, or `… PRIVATE KEY BLOCK-----` for PGP), a body, and an
/// `-----END …` line. The body of a key is base64: letters, digits, `+`, `/`, `=` and line breaks, and nothing else. So:
///
/// - the first `-----END ` after the header closes the block ONLY when everything between is such a body: the block then goes to the
///   end of that line. Anything else between (a space, a `;`, a quote, a word, another header) means this is not a key's body, and
///   what is there must not be hidden (a header in a command, then a `curl … | sh`, then an end line, must not hide the command from the person asked to approve it;
///   a header in a review followed far later by an end line of a certificate must not hide the whole review between);
/// - otherwise the header goes alone, with the run of base64 that follows it directly when that run is long enough to be a key
///   (a block cut before its end).
fn key_block_len(rest: &str) -> Option<usize> {
    let after_begin = rest.strip_prefix(KEY_BEGIN)?;
    let header_line = after_begin.split('\n').next().unwrap_or("");
    // The kind of key is a few capital words (`RSA `, `OPENSSH `, `PGP `, nothing) before `PRIVATE KEY-----`.
    let (tail_at, tail) = KEY_HEADER_TAILS.iter().find_map(|tail| header_line.find(tail).map(|at| (at, *tail)))?;
    if !header_line[..tail_at].chars().all(|c| c.is_ascii_uppercase() || c == ' ') || tail_at > 24 {
        return None;
    }
    let header_len = KEY_BEGIN.len() + tail_at + tail.len();
    let body = &rest[header_len..];
    let is_base64 = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '\n' | '\r');
    if let Some(end_at) = body.find("-----END ")
        && body[..end_at].chars().all(is_base64)
    {
        let end_line = &body[end_at..];
        let line_len = end_line.split('\n').next().unwrap_or("").trim_end().len();
        return Some(header_len + end_at + line_len);
    }
    // No end that closes it: the body is what follows directly, a run of base64 and line breaks.
    let run: String = body.chars().take_while(|c| is_base64(*c)).collect();
    if run.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 32 { Some(header_len + run.len()) } else { Some(header_len) }
}


#[cfg(test)]
#[path = "env_shapes_tests.rs"]
mod tests;
