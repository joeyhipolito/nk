//! What a check inherits from the process that starts it.
//!
//! The rule is `nk_core::env`, the one place it is written (a worker calls the same function).
//! A check is no agent runtime, so it keeps none of the runtimes' own keys. A name the person lets
//! through by exact name (`--pass-env`, the `pass_env` setting, or the parent's own `NK_PASS_ENV`)
//! is passed.

use std::ffi::OsString;

/// The variables a check inherits: every one of `parent` that the rule in `nk_core::env` does not
/// drop. The names in `pass_env` and in the parent's own `NK_PASS_ENV` are let through. A name that
/// is not text is not passed on.
pub fn inherited_env(parent: impl IntoIterator<Item = (OsString, OsString)>, pass_env: &[String]) -> Vec<(OsString, OsString)> {
    nk_core::env::inherited(parent, None, pass_env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(list: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        list.iter().map(|(n, v)| (OsString::from(n), OsString::from(v))).collect()
    }

    fn names(list: &[(OsString, OsString)]) -> Vec<String> {
        let mut out: Vec<String> = list.iter().map(|(n, _)| n.to_string_lossy().to_string()).collect();
        out.sort();
        out
    }

    #[test]
    fn a_check_gets_the_cores_rule_with_no_runtime_key() {
        let parent = vars(&[
            ("PATH", "/bin"), ("CREW_TOKEN", "t"), ("ANTHROPIC_API_KEY", "k"), ("OPENAI_API_KEY", "k"), ("CODEX_API_KEY", "k"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "t"), ("TERM_SESSION_ID", "w0"),
            ("DATABASE_URL", "postgres://a:b@h/d"), ("API_URL", "https://h/x?token=t"), ("HOMEPAGE", "https://example.com/a"),
        ]);
        assert_eq!(names(&inherited_env(parent, &[])), ["HOMEPAGE", "PATH", "TERM_SESSION_ID"]);
    }

    #[test]
    fn names_passed_by_flag_or_by_the_parents_own_nk_pass_env_get_through_by_exact_name_only() {
        let mut parent = vars(&[("PATH", "/bin"), ("GH_TOKEN", "t"), ("GH_TOKEN2", "t"), ("NK_TEST_ONE", "1"), ("NK_OTHER", "2"), ("DATABASE_URL", "postgres://a:b@h/d")]);
        parent.push((OsString::from("NK_PASS_ENV"), OsString::from("NK_TEST_ONE: :DATABASE_URL")));
        let got = names(&inherited_env(parent, &["GH_TOKEN".to_string()]));
        assert_eq!(got, ["DATABASE_URL", "GH_TOKEN", "NK_TEST_ONE", "PATH"]);
    }
}
