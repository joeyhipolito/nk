//! Tests of the environment rule in `env.rs`.

use super::*;

fn names(list: &[(OsString, OsString)]) -> Vec<String> {
    let mut out: Vec<String> = list.iter().map(|(n, _)| n.to_string_lossy().to_string()).collect();
    out.sort();
    out
}

fn vars(list: &[&str]) -> Vec<(OsString, OsString)> {
    list.iter().map(|n| (OsString::from(n), OsString::from("v"))).collect()
}

const CLAUDE: Option<Runtime> = Some(Runtime::Claude);
const CODEX: Option<Runtime> = Some(Runtime::Codex);

#[test]
fn every_kind_of_sensitive_name_is_dropped() {
    for name in [
        "CREW_TOKEN", "MY_TOKEN_X", "DB_SECRET", "MYSQL_PASSWORD", "X_PASSWD", "AWS_PROFILE", "GOOGLE_CREDENTIALS", "COOKIE_JAR",
        "PRIVATE_THING", "STRIPE_KEY", "FOO_AUTH", "SSH_AUTH_SOCK", "SSH_AGENT_PID", "GPG_AGENT_INFO", "CREW_SERVER",
        "NK_PASS_ENV", "AWS_REGION", "GH_HOST", "GITHUB_ACTIONS", "OPENAI_ORG", "ANTHROPIC_BASE_URL", "GOOGLE_CLOUD_PROJECT",
        "AZURE_TENANT", "LINEAR_TEAM", "github_pat_token", "openai_api_key", "MY_SESSION", "DBUS_SESSION_BUS_ADDRESS",
        "xdg_session_type",
    ] {
        assert_eq!(fate(name, "v", CLAUDE, &[]), Fate::Dropped, "{name}");
    }
}

#[test]
fn the_variables_of_the_app_nika_are_dropped_as_the_old_crew_ones_are() {
    for name in ["NIKA_SERVER", "NIKA_TOKEN", "NIKA_BIN", "NIKA_MARKER", "NIKA_FAKE_DIR", "nika_record_timeout"] {
        assert_eq!(fate(name, "v", CLAUDE, &[]), Fate::Dropped, "{name}");
    }
}

#[test]
fn ordinary_names_are_kept() {
    for name in ["PATH", "HOME", "USER", "LANG", "TERM", "TMPDIR", "SHELL", "PWD", "CARGO_TARGET_DIR", "KEYBOARD", "MONKEY", "AUTHOR", "NODE_ENV"] {
        assert_eq!(fate(name, "v", CLAUDE, &[]), Fate::Kept, "{name}");
    }
}

#[test]
fn session_plumbing_that_carries_no_sign_in_is_kept_whatever_the_word_rule_says() {
    for name in ["SECURITYSESSIONID", "TERM_SESSION_ID", "XDG_SESSION_TYPE", "XDG_SESSION_CLASS", "XDG_SESSION_ID", "XDG_SESSION_DESKTOP"] {
        for runtime in [CLAUDE, CODEX, None] {
            assert_eq!(fate(name, "v", runtime, &[]), Fate::Kept, "{name}");
        }
    }
}

#[test]
fn a_runtime_keeps_only_its_own_key_and_a_check_keeps_none() {
    assert_eq!(fate("ANTHROPIC_API_KEY", "v", CLAUDE, &[]), Fate::LetThrough);
    assert_eq!(fate("CLAUDE_CODE_OAUTH_TOKEN", "v", CLAUDE, &[]), Fate::LetThrough);
    assert_eq!(fate("CLAUDE_CODE_OAUTH_TOKEN", "v", CODEX, &[]), Fate::Dropped);
    assert_eq!(fate("CLAUDE_CODE_OAUTH_TOKEN", "v", None, &[]), Fate::Dropped);
    assert_eq!(fate("OPENAI_API_KEY", "v", CLAUDE, &[]), Fate::Dropped);
    assert_eq!(fate("OPENAI_API_KEY", "v", CODEX, &[]), Fate::LetThrough);
    assert_eq!(fate("CODEX_API_KEY", "v", CODEX, &[]), Fate::LetThrough);
    assert_eq!(fate("CODEX_API_KEY", "v", CLAUDE, &[]), Fate::Dropped);
    assert_eq!(fate("ANTHROPIC_API_KEY", "v", CODEX, &[]), Fate::Dropped);
    for key in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "CODEX_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"] {
        assert_eq!(fate(key, "v", None, &[]), Fate::Dropped, "a check is no runtime: {key}");
    }
}

#[test]
fn a_name_passed_by_exact_name_is_let_through_and_a_near_name_is_not() {
    let pass = vec!["GH_TOKEN".to_string()];
    assert_eq!(fate("GH_TOKEN", "v", CLAUDE, &pass), Fate::LetThrough);
    assert_eq!(fate("GH_TOKEN2", "v", CLAUDE, &pass), Fate::Dropped);
    assert_eq!(fate("gh_token", "v", CLAUDE, &pass), Fate::Dropped);
}

#[test]
fn an_address_with_a_password_drops_the_variable_whatever_its_name() {
    for value in [
        "postgres://app:s3cret@db.internal:5432/app",
        "https://user:pw@example.com/simple",
        "redis://:onlypassword@cache:6379/0",
        "http://proxy:3128 https://u:p@proxy2:3128",
        "x=https://a:b@h/y",
    ] {
        assert_eq!(fate("DATABASE_URL", value, CLAUDE, &[]), Fate::Dropped, "{value}");
        assert_eq!(fate("PIP_INDEX_URL", value, None, &[]), Fate::Dropped, "{value}");
    }
    for value in ["ssh://git@github.com/x/y", "https://example.com/a", "postgres://app:@db/app", "mailto:me@example.com", "https://example.com/p?x=a:b@c", "host:port@thing", "plain text"] {
        assert_eq!(fate("DATABASE_URL", value, CLAUDE, &[]), Fate::Kept, "{value}");
    }
    assert_eq!(fate("DATABASE_URL", "postgres://a:b@h/d", CLAUDE, &["DATABASE_URL".to_string()]), Fate::LetThrough, "by exact name, the person can still let it in");
}

#[test]
fn a_scheme_is_letters_digits_plus_dot_dash_after_a_first_letter_and_anything_else_is_not_an_address() {
    for value in ["1://u:p@h", "9abc://u:p@h", "-x://u:p@h", "+x://u:p@h", ".x://u:p@h", "://u:p@h", "1.2-3+4://u:p@h"] {
        assert_eq!(fate("X_URL", value, CLAUDE, &[]), Fate::Kept, "{value}");
    }
    for value in ["foo+://u:p@h", "git+ssh://u:p@h/x", "a.b-c://u:p@h", "Z9://u:p@h", "see: ssh+git://u:p@h", "a_b://u:p@h"] {
        assert_eq!(fate("X_URL", value, CLAUDE, &[]), Fate::Dropped, "{value}");
    }
}

#[test]
fn an_address_with_a_secret_looking_query_name_is_dropped() {
    for value in [
        "postgres://u@h/db?password=p",
        "https://example.com/x?PASSWD=p",
        "https://example.com/x?a=1&pwd=p",
        "https://example.com/x?a=1;pwd=p",
        "https://example.com/x?token=t",
        "https://example.com/x?secret=s",
        "https://example.com/x?key=k",
        "https://example.com/x?auth=a",
        "https://example.com/x?access_token=t",
        "https://example.com/x?apiKey=k#frag",
        "https://example.com?api-key=k",
        "x=1 https://example.com/x?page=1 https://h/y?key",
    ] {
        assert_eq!(fate("X_URL", value, CLAUDE, &[]), Fate::Dropped, "{value}");
    }
    for value in [
        "https://example.com/x?page=2&sort=asc",
        "https://example.com/x?monkey=1",
        "https://example.com/x?author=1",
        "https://example.com/x#password=p",
        "https://example.com/password?x=1",
        "https://example.com/key",
        "1://h/x?token=t",
    ] {
        assert_eq!(fate("X_URL", value, CLAUDE, &[]), Fate::Kept, "{value}");
    }
}

#[test]
fn passwords_in_text_are_found_once_each_and_only_in_addresses_that_hold_one() {
    let text = "clone https://u:hunter2@git.example/x and \"postgres://app:s3cret@db/app\" again https://u:hunter2@git.example/y ssh://git@h/x https://h/?password=notthis";
    assert_eq!(passwords_in(text), ["hunter2", "s3cret"]);
    assert!(passwords_in("nothing here: a:b@c").is_empty());
    assert!(passwords_in("1://u:p@h").is_empty(), "not an address");
}

#[test]
fn inherited_drops_the_dropped_and_keeps_the_rest() {
    let parent = vars(&["PATH", "HOME", "CREW_TOKEN", "ANTHROPIC_API_KEY", "OPENAI_API_KEY", "SSH_AUTH_SOCK", "GH_TOKEN", "TERM_SESSION_ID"]);
    let got = names(&inherited(parent.clone(), CLAUDE, &["GH_TOKEN".to_string()]));
    assert_eq!(got, ["ANTHROPIC_API_KEY", "GH_TOKEN", "HOME", "PATH", "TERM_SESSION_ID"]);
    let got = names(&inherited(parent.clone(), CODEX, &[]));
    assert_eq!(got, ["HOME", "OPENAI_API_KEY", "PATH", "TERM_SESSION_ID"]);
    let got = names(&inherited(parent, None, &[]));
    assert_eq!(got, ["HOME", "PATH", "TERM_SESSION_ID"]);
}

#[test]
fn inherited_drops_a_variable_whose_value_has_a_password_and_keeps_its_neighbours() {
    let parent = vec![
        (OsString::from("PATH"), OsString::from("/bin")),
        (OsString::from("DATABASE_URL"), OsString::from("postgres://u:p@h/d")),
        (OsString::from("PLAIN_URL"), OsString::from("https://example.com")),
    ];
    assert_eq!(names(&inherited(parent, CLAUDE, &[])), ["PATH", "PLAIN_URL"]);
}

#[test]
fn the_parents_own_nk_pass_env_lets_the_names_it_lists_through() {
    let mut parent = vars(&["PATH", "NK_TEST_ONE", "NK_TEST_TWO", "NK_OTHER", "GH_TOKEN"]);
    parent.push((OsString::from("NK_PASS_ENV"), OsString::from("NK_TEST_ONE: NK_TEST_TWO::GH_TOKEN")));
    let got = names(&inherited(parent, CLAUDE, &[]));
    assert_eq!(got, ["GH_TOKEN", "NK_TEST_ONE", "NK_TEST_TWO", "PATH"], "NK_PASS_ENV itself and NK_OTHER stay out");
}

#[test]
fn a_name_that_is_not_text_is_not_passed_on() {
    use std::os::unix::ffi::OsStringExt;
    let parent = vec![(OsString::from_vec(vec![0x66, 0xff, 0x6f]), OsString::from("v")), (OsString::from("PATH"), OsString::from("/bin"))];
    assert_eq!(names(&inherited(parent, CLAUDE, &[])), ["PATH"]);
}

#[test]
fn a_check_and_a_worker_get_the_same_answer_except_for_the_runtimes_own_keys() {
    let parent = vec![
        (OsString::from("PATH"), OsString::from("/bin")),
        (OsString::from("CREW_TOKEN"), OsString::from("t")),
        (OsString::from("DATABASE_URL"), OsString::from("postgres://a:b@h/d")),
        (OsString::from("ANTHROPIC_API_KEY"), OsString::from("k")),
    ];
    assert_eq!(names(&inherited(parent.clone(), None, &[])), ["PATH"]);
    assert_eq!(names(&inherited(parent, CLAUDE, &[])), ["ANTHROPIC_API_KEY", "PATH"]);
}

#[test]
fn the_report_lists_names_dropped_and_names_let_through_and_never_a_value() {
    let all = [
        ("PATH", "/bin"),
        ("CREW_TOKEN", "t0ps3cret"),
        ("AWS_REGION", "x"),
        ("ANTHROPIC_API_KEY", "k"),
        ("GH_TOKEN", "g"),
        ("DATABASE_URL", "postgres://u:hunter2@h/d"),
    ]
    .map(|(n, v)| (n.to_string(), v.to_string()));
    let report = report_for(all, CLAUDE, &["GH_TOKEN".to_string()]);
    assert_eq!(report.dropped, ["AWS_REGION", "CREW_TOKEN", "DATABASE_URL"]);
    assert_eq!(report.dropped_for_value, ["DATABASE_URL"]);
    assert_eq!(report.let_through, ["ANTHROPIC_API_KEY", "GH_TOKEN"]);
    let shown = format!("{report:?}");
    assert!(!shown.contains("hunter2") && !shown.contains("t0ps3cret"), "{shown}");
}

#[test]
fn sensitive_values_are_those_dropped_or_let_through_longest_first_without_blanks_or_repeats() {
    let parent = vec![
        (OsString::from("PATH"), OsString::from("/bin")),
        (OsString::from("CREW_TOKEN"), OsString::from("t0ps3cret")),
        (OsString::from("OTHER"), OsString::from("t0ps3cret")),
        (OsString::from("DATABASE_URL"), OsString::from("postgres://u:hunter2@h/d")),
        (OsString::from("EMPTY_TOKEN"), OsString::from("")),
        (OsString::from("ANTHROPIC_API_KEY"), OsString::from("sk-1")),
    ];
    assert_eq!(sensitive_values(parent, CLAUDE, &[]), ["postgres://u:hunter2@h/d", "t0ps3cret", "sk-1"]);
}
