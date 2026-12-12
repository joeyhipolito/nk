//! Requests about the Nanika app the person is using right now: its theme, notifications,
//! layout, opening its settings. No run can do these, because a run only changes a
//! repository; the person's own app can. So they are answered with a button.
//!
//! The rules here are precise on purpose. A message is an app request only when **every word**
//! of it is one this module knows: a verb for changing a setting, the setting's own words, and
//! small fillers. A single word it does not know (`add`, `fix`, `shop.example`, `bug`, `darker`)
//! and the message is left alone, and everything left alone ends up as work. Wrongly saying
//! "app" costs a button nobody presses; wrongly leaving a real request here costs nothing,
//! because the model or the plan still sees it.
//!
//! The reply is written to stand alone: it is what the person reads when their Nanika has no
//! buttons yet, so it never says "press the button". The button appears under it.

use crate::{By, Kind, Triage};
use serde_json::{Value, json};
use std::time::Instant;

/// The most words an app request may have.
const MAX_WORDS: usize = 10;
/// The shortest and longest custom theme name that is taken as a name.
const NAME_LEN: std::ops::RangeInclusive<usize> = 2..=24;

/// A button the person can press under the reply: a command their own Nanika app runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppAction {
    /// What the button says (1 to 40 characters).
    pub label: String,
    /// The app command: `settings.set`, `settings.open` or `layout.switch`.
    pub command: String,
    /// The command's arguments, a JSON object.
    pub args: Value,
}

impl AppAction {
    fn new(label: impl Into<String>, command: &str, args: Value) -> Self {
        Self { label: label.into(), command: command.to_string(), args }
    }

    /// The action as the JSON object `nika send --action` takes: `{"label","command","args"}`.
    pub fn to_json(&self) -> String {
        json!({ "label": self.label, "command": self.command, "args": self.args }).to_string()
    }
}

/// Words that may sit anywhere in an app request without changing what it asks.
const FILLERS: &[&str] = &[
    "please", "pls", "plz", "can", "could", "would", "will", "you", "nk", "the", "my", "a", "an", "it", "this", "app", "crew", "nika", "nanika", "now", "for", "me", "thanks", "thx", "just", "ok",
    "okay", "to", "into", "again", "back",
];
/// Verbs that change a setting.
const SET_VERBS: &[&str] = &["set", "switch", "change", "use", "go", "turn", "enable", "toggle", "put", "select", "pick", "choose", "follow", "match", "on"];

/// A decision for the words of an app request, or `None` when it is not one.
pub(crate) fn app_request(message: &str) -> Option<Triage> {
    let started = Instant::now();
    let words = words_of(message)?;
    let (reply, action) = theme(&words).or_else(|| notifications(&words)).or_else(|| layout(&words)).or_else(|| open_settings(&words))?;
    Some(Triage { kind: Kind::App, size: None, reply: Some(reply), action: Some(action), by: By::Rules, note: None, elapsed: started.elapsed(), usage: None })
}

/// The words of the message, lowercase, with the edges of each word stripped of punctuation.
/// `None` when the message is not short and plain: too many words, a code block, a URL, a path,
/// a file name (`settings.rs`) or a word with an odd character in it.
fn words_of(message: &str) -> Option<Vec<String>> {
    if message.contains('`') {
        return None;
    }
    let raw: Vec<&str> = message.split_whitespace().collect();
    if raw.len() > MAX_WORDS {
        return None;
    }
    let mut words = Vec::new();
    for word in raw {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase().replace('\u{2019}', "'");
        if word.is_empty() {
            continue;
        }
        if !word.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '\'') {
            return None;
        }
        words.push(word);
    }
    if words.is_empty() { None } else { Some(words) }
}

/// Whether every word is one of the known lists.
fn only(words: &[String], lists: &[&[&str]]) -> bool {
    words.iter().all(|w| lists.iter().any(|list| list.contains(&w.as_str())))
}

fn has(words: &[String], any: &[&str]) -> bool {
    words.iter().any(|w| any.contains(&w.as_str()))
}

/// The words that are not in `lists`.
fn left_over<'a>(words: &'a [String], lists: &[&[&str]]) -> Vec<&'a str> {
    words.iter().map(String::as_str).filter(|w| !lists.iter().any(|list| list.contains(w))).collect()
}

// ------------------------------------------------------------------------------- theme

const THEME_WORDS: &[&str] = &["theme", "themes", "mode", "dark", "light", "system", "darkmode", "lightmode", "nightmode", "daymode", "night", "day", "colour", "color", "scheme"];
/// Words a custom theme's name can never be: they describe a wish, not a theme.
const NOT_A_NAME: &[&str] = &[
    "default", "new", "different", "other", "another", "something", "better", "nicer", "darker", "lighter", "brighter", "same", "previous", "last", "old", "original", "normal",
    "nice", "pretty", "cool", "good", "custom", "one", "bigger", "smaller", "off", "none", "nothing", "everything", "all", "next", "random", "fancy", "bad", "ugly",
];

/// `set theme to light`, `switch to dark mode`, `darkmode please`, `use the system theme`,
/// `set theme to solarized`.
fn theme(words: &[String]) -> Option<(String, AppAction)> {
    let named = has(words, &["theme", "themes", "mode", "darkmode", "lightmode", "nightmode", "daymode"]);
    if !named || has(words, &["off", "disable", "disabled"]) {
        return None;
    }
    let value = if only(words, &[FILLERS, SET_VERBS, THEME_WORDS]) {
        let dark = has(words, &["dark", "darkmode", "nightmode"]) || phrase(words, "night", "mode");
        let light = has(words, &["light", "lightmode", "daymode"]) || phrase(words, "day", "mode");
        let system = has(words, &["system"]);
        match (dark, light, system) {
            (true, false, false) => "dark".to_string(),
            (false, true, false) => "light".to_string(),
            (false, false, true) => "system".to_string(),
            _ => return None,
        }
    } else {
        // `set theme to solarized`: exactly one word we do not know, next to the word `theme`.
        if !has(words, &["theme"]) || has(words, &["dark", "light", "system"]) {
            return None;
        }
        let unknown = left_over(words, &[FILLERS, SET_VERBS, THEME_WORDS]);
        let [name] = unknown.as_slice() else { return None };
        let plain = NAME_LEN.contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') && !name.chars().all(|c| c.is_ascii_digit());
        if !plain || NOT_A_NAME.contains(name) {
            return None;
        }
        (*name).to_string()
    };
    let (label, by_hand) = if value == "system" {
        ("Follow the system".to_string(), "set Theme to Follow the system".to_string())
    } else {
        (format!("Switch to {value}"), format!("set Theme to {value}"))
    };
    let reply = format!("That is a setting of the Nanika app you are using, so no run can change it: open Settings with ⌘, and {by_hand} (or type /theme {value} in the message box once your Nanika has it).");
    Some((reply, AppAction::new(label, "settings.set", json!({ "setting": "theme", "value": value }))))
}

/// Whether `first` is directly followed by `second`.
fn phrase(words: &[String], first: &str, second: &str) -> bool {
    words.windows(2).any(|pair| pair[0] == first && pair[1] == second)
}

// ------------------------------------------------------------------------ notifications

const NOTIFICATION_WORDS: &[&str] = &["notifications", "notification", "notifs", "notif"];
const NOTIFICATION_VERBS: &[&str] = &["set", "switch", "turn", "enable", "disable", "mute", "unmute", "silence", "toggle", "on", "off"];

/// `turn off notifications`, `notifications on`, `mute notifications`.
fn notifications(words: &[String]) -> Option<(String, AppAction)> {
    if !has(words, NOTIFICATION_WORDS) || !only(words, &[FILLERS, NOTIFICATION_WORDS, NOTIFICATION_VERBS]) {
        return None;
    }
    let off = has(words, &["off", "disable", "mute", "silence"]);
    let on = has(words, &["on", "enable", "unmute"]);
    let value = match (on, off) {
        (true, false) => "on",
        (false, true) => "off",
        _ => return None,
    };
    let reply = format!("That is a setting of the Nanika app you are using, so no run can change it: open Settings with ⌘, and turn Notifications {value}.");
    Some((reply, AppAction::new(format!("Turn notifications {value}"), "settings.set", json!({ "setting": "notifications", "value": value }))))
}

// ----------------------------------------------------------------------------- layout

const LAYOUTS: &[&str] = &["classic", "triage", "focus", "lanes", "desk"];
const LAYOUT_VERBS: &[&str] = &["use", "switch", "set", "change", "go", "put", "select", "pick", "choose", "open", "show"];

/// `use the desk layout`, `switch to focus layout`, `layout lanes`.
fn layout(words: &[String]) -> Option<(String, AppAction)> {
    if !has(words, &["layout"]) || !only(words, &[FILLERS, LAYOUT_VERBS, LAYOUTS, &["layout"]]) {
        return None;
    }
    let named: Vec<&str> = words.iter().map(String::as_str).filter(|w| LAYOUTS.contains(w)).collect();
    let [name] = named.as_slice() else { return None };
    let reply = format!("That is a view of the Nanika app you are using, so no run can change it: pick the {name} layout in the app's layout switcher.");
    Some((reply, AppAction::new(format!("Switch to {name} layout"), "layout.switch", json!({ "name": name }))))
}

// ------------------------------------------------------------------------------ settings

const SETTINGS_WORDS: &[&str] = &["settings", "preferences", "prefs"];
const SETTINGS_VERBS: &[&str] = &["open", "show", "go", "take", "bring", "launch", "pull", "up", "pane", "window", "page", "screen"];

/// `open settings`, `preferences please`.
fn open_settings(words: &[String]) -> Option<(String, AppAction)> {
    if !has(words, SETTINGS_WORDS) || !only(words, &[FILLERS, SETTINGS_WORDS, SETTINGS_VERBS]) {
        return None;
    }
    let reply = "That is the Nanika app you are using, so no run can do it: open Settings yourself with the ⌘, shortcut.".to_string();
    Some((reply, AppAction::new("Open settings", "settings.open", json!({}))))
}
