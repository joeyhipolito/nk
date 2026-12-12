//! Requests about the Nanika app itself: the rules both ways (a request to change the app's own
//! setting is `App`, building or fixing anything is left alone and so ends up as work), the
//! button each one gets, and the model's `app` answer read strictly.

use super::*;
use serde_json::json;

/// The decision the rules give a message, which must be `App` with a button.
fn app(text: &str) -> (String, AppAction) {
    let decided = rules(text).unwrap_or_else(|| panic!("the rules should decide {text:?}"));
    assert_eq!((decided.kind, decided.size, decided.by), (Kind::App, None, By::Rules), "{text:?}");
    assert_eq!((decided.note.as_deref(), decided.usage.is_none()), (None, true), "{text:?}");
    let action = decided.action.unwrap_or_else(|| panic!("an app decision has a button: {text:?}"));
    (decided.reply.unwrap_or_else(|| panic!("an app decision has a reply: {text:?}")), action)
}

fn button(text: &str) -> (String, String, serde_json::Value) {
    let (_, action) = app(text);
    (action.label, action.command, action.args)
}

fn theme_button(value: &str, label: &str) -> (String, String, serde_json::Value) {
    (label.to_string(), "settings.set".to_string(), json!({ "setting": "theme", "value": value }))
}

#[test]
fn the_app_may_be_named_by_its_new_names_as_well_as_the_old_one() {
    for text in ["set the nika theme to light", "set the nanika theme to light", "set the crew theme to light"] {
        assert_eq!(button(text), theme_button("light", "Switch to light"), "{text:?}");
    }
}

#[test]
fn a_theme_request_gets_the_button_that_sets_that_theme() {
    for text in [
        "set theme to light",
        "Set Theme To Light.",
        "@nk set theme to light",
        "switch to light mode",
        "light mode please",
        "lightmode",
        "day mode",
        "use the light theme",
        "switch the theme to light mode please",
        "can you please switch the theme to light mode?",
    ] {
        assert_eq!(button(text), theme_button("light", "Switch to light"), "{text:?}");
    }
    for text in [
        "set theme to darkmode",
        "@nk set theme to darkmode",
        "switch to dark mode",
        "darkmode please",
        "dark mode",
        "night mode",
        "nightmode",
        "turn on dark mode",
        "use the dark theme",
        "go dark mode",
        "change my theme to dark",
    ] {
        assert_eq!(button(text), theme_button("dark", "Switch to dark"), "{text:?}");
    }
    for text in ["set theme to system", "use the system theme", "follow the system theme", "match the system theme please"] {
        assert_eq!(button(text), theme_button("system", "Follow the system"), "{text:?}");
    }
    for (text, name) in [("set theme to solarized", "solarized"), ("switch the theme to nord", "nord"), ("use the gruvbox-dark theme", "gruvbox-dark")] {
        assert_eq!(button(text), theme_button(name, &format!("Switch to {name}")), "{text:?}");
    }
}

#[test]
fn notifications_on_and_off_get_their_buttons() {
    for text in ["turn off notifications", "notifications off", "mute notifications", "disable notifications please", "switch notifications off", "set notifications to off"] {
        assert_eq!(
            button(text),
            ("Turn notifications off".to_string(), "settings.set".to_string(), json!({ "setting": "notifications", "value": "off" })),
            "{text:?}"
        );
    }
    for text in ["turn on notifications", "turn notifications on", "enable notifications", "unmute notifications", "notifications on"] {
        assert_eq!(
            button(text),
            ("Turn notifications on".to_string(), "settings.set".to_string(), json!({ "setting": "notifications", "value": "on" })),
            "{text:?}"
        );
    }
}

#[test]
fn a_layout_by_its_name_gets_the_switch_button() {
    for (text, name) in [
        ("use the desk layout", "desk"),
        ("switch to the focus layout", "focus"),
        ("layout lanes", "lanes"),
        ("@nk use the classic layout please", "classic"),
        ("change to the triage layout", "triage"),
    ] {
        assert_eq!(button(text), (format!("Switch to {name} layout"), "layout.switch".to_string(), json!({ "name": name })), "{text:?}");
    }
}

#[test]
fn opening_the_settings_gets_the_open_button_with_no_arguments() {
    for text in ["open settings", "open the settings", "preferences please", "can you open the preferences?", "show me the settings", "go to settings", "@nk open settings"] {
        assert_eq!(button(text), ("Open settings".to_string(), "settings.open".to_string(), json!({})), "{text:?}");
    }
}

#[test]
fn every_reply_is_one_sentence_naming_the_keyboard_way() {
    for text in ["set theme to light", "set theme to system", "turn off notifications", "open settings", "use the desk layout"] {
        let (reply, _) = app(text);
        assert_eq!(reply.matches(". ").count() + reply.matches(".\n").count(), 0, "one sentence: {reply}");
        assert!(reply.ends_with('.'), "{reply}");
        assert!(!reply.to_lowercase().contains("button"), "the reply must stand without a button: {reply}");
    }
    assert!(app("set theme to light").0.contains("⌘,"));
    assert!(app("set theme to light").0.contains("/theme light"));
    assert!(app("set theme to system").0.contains("/theme system"));
    assert!(app("open settings").0.contains("⌘,"));
}

#[test]
fn a_button_fits_what_nika_allows() {
    for text in ["set theme to light", "set theme to solarized", "turn off notifications", "use the desk layout", "open settings", "set theme to a-very-long-name-ok"] {
        let Some(decided) = rules(text) else { continue };
        let action = decided.action.unwrap();
        assert!((1..=40).contains(&action.label.chars().count()), "{}", action.label);
        assert!((1..=64).contains(&action.command.len()));
        assert!(action.args.is_object() && action.to_json().len() < 2048);
    }
    assert!(rules("set theme to an-extremely-long-theme-name-that-is-too-long").is_none());
}

#[test]
fn the_action_is_written_as_the_json_nika_send_takes() {
    let (_, action) = app("set theme to light");
    let parsed: serde_json::Value = serde_json::from_str(&action.to_json()).unwrap();
    assert_eq!(parsed, json!({ "label": "Switch to light", "command": "settings.set", "args": { "setting": "theme", "value": "light" } }));
}

#[test]
fn building_or_fixing_something_is_never_an_app_request() {
    for text in [
        "add dark mode to shop.example",
        "fix the theme switcher bug",
        "make the board's dark theme darker",
        "change the default theme in settings.rs to light",
        "implement dark mode for the website",
        "add a light theme to the dashboard",
        "the dark mode toggle is broken",
        "update the theme tokens in crates/crew-desktop",
        "write a test for notifications",
        "fix notifications not firing on mobile",
        "refactor the settings page",
        "add a layout switcher to the app",
        "set the default theme to light in the config file",
        "make the theme darker",
        "turn off notifications for this channel",
        "add notifications to the desk layout",
        "switch the shop.example site to dark mode",
        "open a PR for dark mode",
        "open settings.json and fix the typo",
        "dark mode for the landing page",
        "set theme to light and dark both",
        "set theme to something nicer",
        "switch the theme to the old one",
        "rename the focus layout to calm",
        "use the desk layout in the tests",
        "set theme",
        "theme",
        "set theme to light ```css body { color: red }```",
        "set theme to light https://example.com",
        "please could you maybe switch the whole theme over to the light variant for me today",
    ] {
        assert!(rules(text).is_none(), "{text:?} is work and must be left alone");
    }
}

#[test]
fn questions_and_refusals_about_the_app_are_left_alone_too() {
    for text in [
        "how do I switch to dark mode?",
        "what theme am I on",
        "why is dark mode flickering?",
        "don't switch to dark mode",
        "do not turn off notifications",
        "which layouts are there",
        "do: set theme to light",
    ] {
        assert!(rules(text).is_none(), "{text:?}");
    }
}

#[test]
fn chat_is_still_chat_and_the_rules_never_say_work_or_question() {
    assert_eq!(rules("yow").unwrap().kind, Kind::Chat);
    assert_eq!(rules("ok thanks").unwrap().kind, Kind::Chat);
    for text in ["fix the build", "why does it fail?", "set theme to light please", "turn off notifications", "implement the parser"] {
        if let Some(decided) = rules(text) {
            assert_eq!(decided.kind, Kind::App, "{text:?}");
        }
    }
}

#[test]
fn an_app_decision_describes_itself_for_a_log_line() {
    let decided = rules("@nk set theme to light").unwrap();
    assert!(decided.describe().starts_with("app, by the rules in 0."), "{}", decided.describe());
    assert_eq!(Kind::App.as_str(), "app");
}

#[test]
fn triage_with_an_app_request_does_not_call_the_model() {
    let fake = Fake::new(vec![]);
    let decided = triage(&TriageRequest::new("@nk set theme to light"), &fake, &CancelToken::new());
    assert_eq!((decided.kind, decided.by), (Kind::App, By::Rules));
    assert_eq!(fake.calls(), 0);
}

// ----------------------------------------------------------------------------- model

const APP_ANSWER: &str = r#"{"kind":"app","reply":"That is a setting of the Nanika app: open Settings with Command-comma and set Theme to light.","action":{"label":"Switch to light","command":"settings.set","args":{"setting":"theme","value":"light"}}}"#;

#[test]
fn the_model_can_say_app_with_a_button() {
    let decided = model("make the app bright", APP_ANSWER);
    assert_eq!((decided.kind, decided.size, decided.by, decided.note.as_deref()), (Kind::App, None, By::Model, None));
    assert!(decided.reply.as_deref().unwrap().contains("open Settings"));
    let action = decided.action.unwrap();
    assert_eq!((action.label.as_str(), action.command.as_str()), ("Switch to light", "settings.set"));
    assert_eq!(action.args, json!({ "setting": "theme", "value": "light" }));
}

#[test]
fn each_of_the_three_commands_is_read() {
    let layout = model("x", r#"{"kind":"app","reply":"r","action":{"label":"Switch to desk layout","command":"layout.switch","args":{"name":"desk"}}}"#);
    assert_eq!(layout.action.unwrap().args, json!({ "name": "desk" }));
    let open = model("x", r#"{"kind":"app","reply":"r","action":{"label":"Open settings","command":"settings.open","args":{}}}"#);
    assert_eq!(open.action.unwrap().command, "settings.open");
    let open_without_args = model("x", r#"{"kind":"app","reply":"r","action":{"label":"Open settings","command":"settings.open"}}"#);
    assert_eq!(open_without_args.action.unwrap().args, json!({}));
}

#[test]
fn an_app_answer_without_an_action_is_app_with_the_reply_only() {
    for text in [r#"{"kind":"app","reply":"Change your avatar in Settings."}"#, r#"{"kind":"app","reply":"Change your avatar in Settings.","action":null}"#] {
        let decided = model("change my avatar", text);
        assert_eq!((decided.kind, decided.action.is_none(), decided.reply.as_deref()), (Kind::App, true, Some("Change your avatar in Settings.")), "{text}");
    }
}

#[test]
fn arguments_the_app_does_not_read_are_dropped_from_the_button() {
    let decided = model(
        "x",
        r#"{"kind":"app","reply":"r","action":{"label":"Switch to light","command":"settings.set","args":{"setting":"theme","value":"light","run":"rm -rf /"},"extra":1}}"#,
    );
    assert_eq!(decided.action.unwrap().args, json!({ "setting": "theme", "value": "light" }));
}

#[test]
fn a_long_app_reply_is_cut_like_a_chat_reply() {
    let long = "a".repeat(2_000);
    let decided = model("x", &format!(r#"{{"kind":"app","reply":"{long}"}}"#));
    assert_eq!(decided.kind, Kind::App);
    assert!(decided.reply.unwrap().chars().count() <= 600);
}

#[test]
fn a_bad_app_answer_falls_toward_work_with_the_reason() {
    let cases: &[(&str, &str)] = &[
        (r#"{"kind":"app"}"#, "no reply"),
        (r#"{"kind":"app","reply":""}"#, "no reply"),
        (r#"{"kind":"app","reply":7}"#, "no reply"),
        (r#"{"kind":"app","reply":"r","action":"settings.set"}"#, "label"),
        (r#"{"kind":"app","reply":"r","action":{"label":"","command":"settings.set","args":{"setting":"theme","value":"light"}}}"#, "label"),
        (
            r#"{"kind":"app","reply":"r","action":{"label":"A label that is much longer than forty characters allow","command":"settings.set","args":{"setting":"theme","value":"light"}}}"#,
            "label",
        ),
        (r#"{"kind":"app","reply":"r","action":{"label":"Run it","command":"shell.run","args":{"cmd":"ls"}}}"#, "does not run from a message"),
        (r#"{"kind":"app","reply":"r","action":{"label":"Quit","command":"app.quit","args":{}}}"#, "does not run from a message"),
        (r#"{"kind":"app","reply":"r","action":{"label":"Send","command":"message.send","args":{"text":"hi"}}}"#, "does not run from a message"),
        (r#"{"kind":"app","reply":"r","action":{"label":"Switch","command":"settings.set","args":{"setting":"theme"}}}"#, "\"value\""),
        (r#"{"kind":"app","reply":"r","action":{"label":"Switch","command":"settings.set","args":{"value":"light"}}}"#, "\"setting\""),
        (r#"{"kind":"app","reply":"r","action":{"label":"Switch","command":"settings.set","args":{"setting":"theme","value":5}}}"#, "\"value\""),
        (r#"{"kind":"app","reply":"r","action":{"label":"Switch","command":"layout.switch","args":{}}}"#, "\"name\""),
        (r#"{"kind":"app","reply":"r","action":{"label":"Switch","command":"settings.set"}}"#, "\"setting\""),
    ];
    for (text, note_has) in cases {
        is_the_fallback(&model("anything", text), note_has);
    }
}

#[test]
fn the_prompt_teaches_the_app_kind_with_the_same_distinction() {
    let prompt = crate::model::build_prompt(&TriageRequest::new("set theme to light"));
    for wanted in ["\"app\"", "Nanika chat app", "add dark mode to the shop.example site", "fix the theme switcher bug", "settings.set", "layout.switch", "settings.open", "When in doubt, answer \"work\""] {
        assert!(prompt.contains(wanted), "{wanted} in {prompt}");
    }
}

#[test]
fn triage_hands_a_model_app_answer_on_with_its_button() {
    let fake = Fake::says(APP_ANSWER);
    let decided = triage(&TriageRequest::new("could the app be a bit brighter"), &fake, &CancelToken::new());
    assert_eq!((decided.kind, decided.by, fake.calls()), (Kind::App, By::Model, 1));
    assert_eq!(decided.action.unwrap().label, "Switch to light");
}
