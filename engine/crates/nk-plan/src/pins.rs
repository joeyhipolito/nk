//! A plan pins a runtime only when the request names the workers.
//!
//! `RUNTIME: codex` on a phase makes every attempt of it run on Codex, whatever else is set up. The
//! planner is told to write it only when the request says which workers to use; this is the check in
//! code that says so when it did anyway, because the prompt is a request and the checker is not.

use nk_core::{MissionSpec, Runtime};

/// How a runtime is named in a request: lower case.
fn name(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Claude => "claude",
        Runtime::Codex => "codex",
    }
}

/// The words, before a match, that turn a direction into its opposite (with `instead of`, handled in [`discounted`]).
const NEGATIONS: [&str; 8] = ["not", "don't", "dont", "never", "no", "without", "avoid", "stop"];

/// The words, before a match, that make it talk about using the workers instead of directing it: "decide whether to use Codex
/// workers", "a note about when to use Codex workers", "if you can, use ...", "how to use ...", "why use ...". The modal verbs
/// (could, would, can, should) are left out on purpose: a polite request uses them, and "Could you use Codex workers for this
/// run?" is a direction.
const TALKING: [&str; 6] = ["when", "whether", "if", "how", "why", "about"];

/// How many words before a match are looked at for a negation or a talking word.
const NEGATION_WINDOW: usize = 5;

/// Whether `text` holds `phrase` as whole words, at least once without a negation or a talking word in the (up to) five words of
/// its own sentence before it.
fn has_phrase(text: &str, phrase: &str) -> bool {
    let mut from = 0;
    while let Some(found) = text[from..].find(phrase) {
        let start = from + found;
        let before = text[..start].chars().next_back();
        if !before.is_some_and(char::is_alphanumeric) && !discounted(&text[..start]) {
            return true;
        }
        from = start + phrase.len();
    }
    false
}

/// Whether one of the last five words of `before`, in the same sentence as what follows, takes away its direction: a negation
/// (`not`, `don't`, `never`, `no`, `without`, `avoid`, `stop`, `instead of`) or a talking word (`when`, `whether`, `if`, `how`,
/// `why`, `about`). The sentence starts after the last word that ends in `.`, `!`, `?` or `;` (looked at before its punctuation is
/// trimmed), so a "don't" in the sentence before does not reach the next one.
fn discounted(before: &str) -> bool {
    let raw: Vec<&str> = before.split_whitespace().collect();
    let start = raw.iter().rposition(|word| word.ends_with(['.', '!', '?', ';'])).map_or(0, |at| at + 1);
    let sentence = &raw[start..];
    let words: Vec<&str> =
        sentence[sentence.len().saturating_sub(NEGATION_WINDOW)..].iter().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')).collect();
    words
        .iter()
        .enumerate()
        .any(|(at, word)| NEGATIONS.contains(word) || TALKING.contains(word) || (*word == "instead" && words.get(at + 1) == Some(&"of")))
}

/// Whether `text` says, in words that direct, that `runtime`'s workers are to be used: "use <name> workers", "using <name> workers",
/// "<name> workers for every phase / for all phases / for this run / only", "only <name> workers", "runtime: <name>" (and its `=`
/// forms), "use <name> for every phase / for all phases / for this run", "run it / this / them on <name>". Words that only talk
/// about the workers ("why the Codex worker crashes", "the problem with Codex workers", "Codex workers on this Mac crash", "do not
/// use Codex workers", "a note about when to use Codex for code review") do not count, and neither does a match with a negation or
/// a talking word among the five words before it in its own sentence. Where it is in doubt the answer is no, and the pin is
/// flagged: a flag costs the reader a line, a missed flag costs a run.
pub(crate) fn asks_for(text: &str, runtime: Runtime) -> bool {
    let text = text.replace('\u{2019}', "'").split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let n = name(runtime);
    let mut phrases: Vec<String> = Vec::new();
    for lead in ["use", "using", "only"] {
        phrases.push(format!("{lead} {n} workers"));
    }
    for tail in ["for every phase", "for all phases", "for this run", "only"] {
        phrases.push(format!("{n} workers {tail}"));
        if tail != "only" {
            phrases.push(format!("use {n} {tail}"));
        }
    }
    phrases.extend([format!("runtime: {n}"), format!("runtime:{n}"), format!("runtime={n}"), format!("runtime = {n}")]);
    for what in ["it", "this", "them"] {
        phrases.push(format!("run {what} on {n}"));
    }
    phrases.iter().any(|phrase| has_phrase(&text, phrase))
}

/// What a person should look at about the runtimes a plan pins: one line for each runtime some phase pins that neither `goal` nor
/// any message of `thread` (the request's own words, and what was said earlier in its thread) asks for ("The plan pins Codex
/// workers, which the request did not ask for."), in the order the plan first pins them. A plan that pins nothing, or only what
/// was asked for, has none.
pub fn pin_concerns(goal: &str, thread: &[String], spec: &MissionSpec) -> Vec<String> {
    let mut pinned: Vec<Runtime> = Vec::new();
    for runtime in spec.phases.iter().filter_map(|phase| phase.runtime) {
        if !pinned.contains(&runtime) {
            pinned.push(runtime);
        }
    }
    pinned
        .into_iter()
        .filter(|runtime| !asks_for(goal, *runtime) && !thread.iter().any(|message| asks_for(message, *runtime)))
        .map(|runtime| {
            let word = match runtime {
                Runtime::Claude => "Claude",
                Runtime::Codex => "Codex",
            };
            format!("The plan pins {word} workers, which the request did not ask for.")
        })
        .collect()
}
