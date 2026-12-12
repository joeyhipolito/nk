//! Round 6: what the log's redactor asks of the environment rule (why a value is sensitive, and the
//! secret items of a printed address).

use super::*;

fn os(items: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    items.iter().map(|(a, b)| (OsString::from(a), OsString::from(b))).collect()
}

#[test]
fn a_secret_query_item_is_found_in_any_address_in_the_text_and_an_ordinary_one_is_not() {
    let text = "GET https://h.example/x?page=2&token=abc123def456&sort=up and ftp://f/y?api_key=k-999;name=bob and https://h/z?a=1#token=nope";
    assert_eq!(
        secret_query_items_in(text),
        [("token".to_string(), "abc123def456".to_string()), ("api_key".to_string(), "k-999".to_string())]
    );
}

#[test]
fn an_empty_value_and_a_word_in_the_path_are_not_secret_query_items() {
    assert!(secret_query_items_in("https://h/token/x?token=&k=v").is_empty());
    assert!(secret_query_items_in("no address here, token=abc").is_empty());
}

#[test]
fn each_sensitive_variable_says_why_by_its_name_or_by_its_value() {
    let vars = os(&[
        ("PATH", "/bin"),
        ("DEPLOY_TOKEN", "tok-0123"),
        ("DATABASE_URL", "postgres://app:hunter2pw@db/app"),
        ("ANTHROPIC_API_KEY", "sk-live-1"),
        ("EMPTY_TOKEN", ""),
    ]);
    let found = sensitive_vars(vars, CLAUDE_RUNTIME, &[]);
    let why = |value: &str| found.iter().find(|f| f.value == value).map(|f| f.why);
    assert_eq!(why("tok-0123"), Some(Why::Name));
    assert_eq!(why("postgres://app:hunter2pw@db/app"), Some(Why::Address));
    assert_eq!(why("sk-live-1"), Some(Why::Name), "a key the runtime lets through is still a secret of its own");
    assert_eq!(found.len(), 3, "an ordinary variable and an empty value are left out: {found:?}");
}

#[test]
fn a_name_the_rules_name_is_by_name_even_when_its_value_is_also_an_address() {
    let found = sensitive_vars(os(&[("CREW_SERVER", "https://u:pw@crew.example")]), None, &[]);
    assert_eq!(found, [SensitiveVar { value: "https://u:pw@crew.example".into(), why: Why::Name }]);
}

const CLAUDE_RUNTIME: Option<Runtime> = Some(Runtime::Claude);
