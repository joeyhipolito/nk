//! A fake `curl` (a script that records what it was given and prints a canned answer) stands
//! in for the network. Nothing here reaches the internet.

use super::*;
use nk_core::{FaultKind, PhaseKind, Tier};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const KEY: &str = "vck_secret_key_9f3a";

/// A folder with a key file, a fake curl and the files the fake records into.
struct Rig {
    dir: TempDir,
}

impl Rig {
    fn new() -> Self {
        Self { dir: tempfile::tempdir().unwrap() }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn key_file(&self, mode: u32, text: &str) -> PathBuf {
        let path = self.path("key");
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }
    /// A fake curl that records its arguments, its standard input and its environment, then
    /// runs `then` (shell text) to produce its answer.
    fn curl(&self, then: &str) -> PathBuf {
        let program = self.path("curl");
        let script = format!(
            "#!/bin/sh\n/bin/echo \"$@\" > {args}\n/bin/cat > {stdin}\n/usr/bin/env > {env}\n{then}\n",
            args = self.path("args").display(),
            stdin = self.path("stdin").display(),
            env = self.path("env").display(),
        );
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        program
    }
    /// A client whose curl is the fake. Its time limit is generous: a program that was written
    /// a moment ago can take seconds to start when many tests start theirs at once (the system
    /// checks each new executable), and that is not what these tests are about. The tests of
    /// the limit itself set their own.
    fn jev(&self, then: &str) -> Jev {
        Jev::from_key_file(&self.key_file(0o600, &format!("{KEY}\n"))).unwrap().with_curl(self.curl(then)).with_timeout(Duration::from_secs(30))
    }
    fn seen(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }
}

/// An answer in the gateway's shape.
fn answer(choice: &str, probabilities: &str) -> String {
    format!("printf '%s' '{{\"answers\":{{\"pick\":{{\"choice\":\"{choice}\",\"probabilities\":{probabilities},\"confidence\":0.9}}}}}}'")
}

fn question() -> Question {
    Question {
        state: "Task: fix the typo in the README".to_string(),
        instructions: "What is this?".to_string(),
        choices: vec![Choice::new("a", "The first."), Choice::new("b", "The second \"quoted\"\nwith a newline.")],
    }
}

// ---------------------------------------------------------------------- the key file

#[test]
fn a_key_file_that_is_missing_is_refused_with_its_name() {
    let rig = Rig::new();
    let fault = Jev::from_key_file(&rig.path("nope")).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert!(fault.message.contains("does not exist") && fault.message.contains("nope"), "{fault}");
}

#[test]
fn a_key_file_others_can_read_or_write_is_refused_and_says_how_to_fix_it() {
    let rig = Rig::new();
    for mode in [0o644, 0o640, 0o660, 0o604, 0o666, 0o700] {
        let path = rig.key_file(mode, KEY);
        let fault = Jev::from_key_file(&path).unwrap_err();
        assert!(fault.message.contains("chmod 600"), "mode {mode:o}: {fault}");
        assert!(!fault.message.contains(KEY), "{fault}");
    }
}

#[test]
fn a_key_file_only_its_owner_can_use_is_accepted() {
    let rig = Rig::new();
    for mode in [0o600, 0o400] {
        assert!(Jev::from_key_file(&rig.key_file(mode, &format!("  {KEY}\n\n"))).is_ok(), "mode {mode:o}");
    }
}

#[test]
fn a_folder_or_an_empty_or_odd_key_is_refused_without_showing_it() {
    let rig = Rig::new();
    assert!(Jev::from_key_file(rig.dir.path()).unwrap_err().message.contains("not a regular file"));
    for text in ["", "  \n", "two words", "a\"quote\nsecond-line", &"k".repeat(600)] {
        let path = rig.key_file(0o600, text);
        let fault = Jev::from_key_file(&path).unwrap_err();
        assert!(fault.message.contains("usable key"), "{text:?}: {fault}");
        assert!(!fault.message.contains("second-line"), "{fault}");
    }
}

#[test]
fn the_key_never_shows_in_debug_output() {
    let rig = Rig::new();
    let jev = rig.jev("exit 1");
    let shown = format!("{jev:?} {:?}", jev.key);
    assert!(!shown.contains(KEY), "{shown}");
    assert!(shown.contains("redacted"), "{shown}");
}

// ----------------------------------------------------------------------- the request

#[test]
fn the_request_is_a_post_to_the_evaluate_route_with_the_options_in_order() {
    let rig = Rig::new();
    let jev = rig.jev(&answer("a", r#"{"a":0.9,"b":0.1}"#));
    jev.ask(&question()).unwrap();
    let stdin = rig.seen("stdin");
    assert!(stdin.contains("url = \"https://ai-gateway.vercel.sh/v1/evaluate\""), "{stdin}");
    assert!(stdin.contains("request = \"POST\""), "{stdin}");
    assert!(stdin.contains("header = \"Content-Type: application/json\""), "{stdin}");
    assert!(stdin.contains("header = \"Accept;\"") && stdin.contains("header = \"User-Agent;\""), "{stdin}");
    // The body is on one line of the config, with the quotes escaped for curl.
    let body_line = stdin.lines().find(|l| l.starts_with("data-binary = ")).unwrap();
    let unescaped = body_line.trim_start_matches("data-binary = ").trim_matches('"').replace("\\\"", "\"").replace("\\\\", "\\");
    let body: serde_json::Value = serde_json::from_str(&unescaped).unwrap();
    assert_eq!(body["model"], "typesafe-ai/jev");
    assert_eq!(body["state"], "Task: fix the typo in the README");
    let asked = &body["questions"]["pick"];
    assert_eq!(asked["type"], "choice");
    assert_eq!(asked["instructions"], "What is this?");
    assert_eq!(asked["criteria"]["b"], "The second \"quoted\"\nwith a newline.");
    let a = unescaped.find("\"a\":\"The first").unwrap();
    let b = unescaped.find("\"b\":\"The second").unwrap();
    assert!(a < b, "the options keep the order the question gave: {unescaped}");
}

#[test]
fn the_key_reaches_curl_only_on_standard_input() {
    let rig = Rig::new();
    let jev = rig.jev(&answer("a", r#"{"a":0.9,"b":0.1}"#));
    jev.ask(&question()).unwrap();
    assert!(rig.seen("stdin").contains(&format!("header = \"Authorization: Bearer {KEY}\"")));
    assert!(!rig.seen("args").contains(KEY), "{}", rig.seen("args"));
    assert!(!rig.seen("env").contains(KEY));
    assert!(!rig.seen("env").contains("vck_"));
}

#[test]
fn curl_is_started_safely_with_an_empty_environment_and_a_time_limit() {
    let rig = Rig::new();
    let jev = rig.jev(&answer("a", r#"{"a":0.9,"b":0.1}"#)).with_timeout(Duration::from_secs(7));
    jev.ask(&question()).unwrap();
    assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(3), "three seconds unless told otherwise");
    let args = rig.seen("args");
    assert!(args.starts_with("-q "), "-q first so a .curlrc is ignored: {args}");
    for wanted in ["--fail", "--proto =https", "--max-time 7.000", "--config -"] {
        assert!(args.contains(wanted), "{wanted} in {args}");
    }
    assert!(!args.contains(" -L") && !args.contains("--location"), "{args}");
    let env = rig.seen("env");
    assert!(!env.contains("HOME=") && !env.contains("PATH="), "curl gets an empty environment: {env}");
}

#[test]
fn a_question_with_no_options_is_refused_before_anything_starts() {
    let rig = Rig::new();
    let jev = rig.jev(&answer("a", r#"{"a":1.0}"#));
    let mut empty = question();
    empty.choices.clear();
    assert_eq!(jev.ask(&empty).unwrap_err().kind, FaultKind::Invalid);
    assert_eq!(rig.seen("args"), "", "curl was not started");
}

// ------------------------------------------------------------------------ the answer

#[test]
fn an_answer_gives_the_option_its_probability_and_how_long_it_took() {
    let rig = Rig::new();
    let jev = rig.jev(&answer("b", r#"{"a":0.25,"b":0.75}"#));
    let got = jev.ask(&question()).unwrap();
    assert_eq!(got.option, "b");
    assert!((got.probability - 0.75).abs() < 1e-9);
    assert_eq!(got.probabilities, vec![("a".to_string(), 0.25), ("b".to_string(), 0.75)]);
    assert!(got.elapsed > Duration::ZERO);
}

#[test]
fn an_answer_that_cannot_be_used_is_a_fault_for_each_way_it_can_be_wrong() {
    let rig = Rig::new();
    let cases = [
        ("not json", "printf 'oops'"),
        ("empty", "printf ''"),
        ("an error body", r#"printf '{"error":{"message":"nope"}}'"#),
        ("no answers", r#"printf '{"answers":{}}'"#),
        ("an option not offered", &answer("zzz", r#"{"a":0.5,"zzz":0.5}"#)),
        ("no probabilities", r#"printf '{"answers":{"pick":{"choice":"a"}}}'"#),
        ("a probability out of range", &answer("a", r#"{"a":1.5,"b":0.1}"#)),
        ("a probability that is text", &answer("a", r#"{"a":"high","b":0.1}"#)),
        ("no probability for the choice", &answer("a", r#"{"b":0.9}"#)),
        ("a choice that is not text", r#"printf '{"answers":{"pick":{"choice":3,"probabilities":{"a":1}}}}'"#),
    ];
    for (what, script) in cases {
        let fault = rig.jev(script).ask(&question()).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Io, "{what}: {fault}");
        assert!(fault.message.contains("not usable"), "{what}: {fault}");
    }
}

#[test]
fn a_refusal_by_the_gateway_is_a_fault() {
    let rig = Rig::new();
    let fault = rig.jev("exit 22").ask(&question()).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Io);
    assert!(fault.message.contains("refused"), "{fault}");
}

#[test]
fn a_slow_answer_is_a_timeout_and_curls_own_limit_is_one_too() {
    let rig = Rig::new();
    let slow = rig.jev("/bin/sleep 20").with_timeout(Duration::from_millis(300));
    let started = Instant::now();
    let fault = slow.ask(&question()).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Timeout, "{fault}");
    assert!(started.elapsed() < Duration::from_secs(15), "killed from outside, not waited for: {:?}", started.elapsed());
    assert_eq!(rig.jev("exit 28").ask(&question()).unwrap_err().kind, FaultKind::Timeout);
}

#[test]
fn a_curl_that_is_missing_or_fails_says_so_and_never_shows_the_key() {
    let rig = Rig::new();
    let missing = Jev::from_key_file(&rig.key_file(0o600, KEY)).unwrap().with_curl(rig.path("no-such-curl"));
    let fault = missing.ask(&question()).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Io);
    assert!(fault.message.contains("could not start curl"), "{fault}");
    // A curl that complains, with the key in its words.
    let echoing = rig.jev(&format!("/bin/echo 'could not resolve host, sent Authorization: Bearer {KEY}' >&2; exit 6"));
    let fault = echoing.ask(&question()).unwrap_err();
    assert!(fault.message.contains("exit code 6"), "{fault}");
    assert!(!fault.message.contains(KEY), "{fault}");
    assert!(fault.message.contains("<key>"), "{fault}");
}

#[test]
fn an_oversized_answer_is_refused() {
    let rig = Rig::new();
    let fault = rig.jev("/usr/bin/head -c 70000 /dev/zero | /usr/bin/tr '\\0' 'x'").ask(&question()).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Io);
}

// -------------------------------------------------------------------------- tier_for

#[test]
fn the_tier_question_is_the_measured_rubric_and_nothing_added() {
    let q = tier::question("Fix a typo in the security guide", Some("senior-backend-engineer"));
    assert_eq!(q.state, "Persona: senior-backend-engineer\nTask: Fix a typo in the security guide");
    let names: Vec<&str> = q.choices.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["quick", "general", "work", "think"]);
    assert!(q.instructions.starts_with("Which model tier does this task genuinely need?"));
    assert!(q.choices[0].rubric.starts_with("A purely mechanical edit"));
    assert!(q.choices[3].rubric.starts_with("Needs deep judgment"));
    assert_eq!(tier::question("x", None).state, "Persona: none\nTask: x");
}

#[test]
fn a_long_objective_is_cut_before_it_is_sent() {
    let q = tier::question(&"w".repeat(10_000), None);
    assert!(q.state.chars().count() < 4100, "{}", q.state.chars().count());
}

#[test]
fn each_option_stands_for_its_tier_with_its_probability() {
    let rig = Rig::new();
    for (choice, tier) in [("quick", Tier::Quick), ("general", Tier::Work), ("work", Tier::Work), ("think", Tier::Think)] {
        let jev = rig.jev(&answer(choice, &format!(r#"{{"quick":0.05,"general":0.05,"work":0.05,"think":0.05,"{choice}":0.91}}"#)));
        let (got, p) = tier_for(&jev, "do a thing", None, PhaseKind::Work).unwrap();
        assert_eq!(got, tier, "{choice}");
        assert!((p - 0.91).abs() < 1e-9, "{choice}: {p}");
    }
}

#[test]
fn a_review_is_never_started_below_the_work_tier() {
    let rig = Rig::new();
    let jev = rig.jev(&answer("quick", r#"{"quick":0.95,"general":0.02,"work":0.02,"think":0.01}"#));
    assert_eq!(tier_for(&jev, "review it", None, PhaseKind::Review).unwrap().0, Tier::Work);
    assert_eq!(tier_for(&jev, "review it", None, PhaseKind::Work).unwrap().0, Tier::Quick);
}

#[test]
fn a_persona_does_not_raise_the_tier_and_low_confidence_is_not_second_guessed() {
    let rig = Rig::new();
    let jev = rig.jev(&answer("work", r#"{"quick":0.2,"general":0.1,"work":0.45,"think":0.25}"#));
    let (tier, p) = tier_for(&jev, "write up the design notes", Some("architect"), PhaseKind::Work).unwrap();
    assert_eq!(tier, Tier::Work, "no persona floor");
    assert!((p - 0.45).abs() < 1e-9, "a weak answer is still returned, not replaced: {p}");
}

#[test]
fn a_failure_is_passed_on_for_the_caller_to_handle() {
    let rig = Rig::new();
    assert!(tier_for(&rig.jev("exit 22"), "x", None, PhaseKind::Work).is_err());
}

use std::time::Instant;
