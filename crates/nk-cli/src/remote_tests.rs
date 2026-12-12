//! In the command line: the settings, the wiring of a run, the texts of the three commands, `nk serve`'s line and the loop's look at
//! an idle machine. "The machine" is the stand-in for the `colab` tool from `nk-remote`'s `testing`; the real tool is never started.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::remote::{DEFAULT_CHECK_SECS, IdleTurns, RemoteCheckArgs, check_in, checker_for, noting, off_text, serve_check_line, settings_in, settings_path, shell_join, start_idle_watch, status_text};
use nk_check::ProcessChecker;
use nk_core::{CancelToken, Change, CheckSpec, MissionSpec, Outcome, RunId, Workspace, Workspaces};
use nk_remote::{Counts, MachineState, Remote, Status, StopOutcome};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

struct Scene {
    dir: tempfile::TempDir,
    world: PathBuf,
    repo: PathBuf,
    config: PathBuf,
}

impl Drop for Scene {
    fn drop(&mut self) {
        nk_remote::testing::assert_no_ssh(&self.world);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git").current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

impl Scene {
    fn new(more: &str) -> Scene {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (program, world) = nk_remote::testing::write_stand_in(&root.join("tool")).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let config = root.join("cfg").join("remote.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let text = format!(
            r##"{{"program": "{}", "remote_root": "{}", "machine": "nk-test"{more}, "repositories": [{{"repo": "{}", "send_when": ["#remote"]}}]}}"##,
            program.display(),
            root.join("machine-root").display(),
            repo.display()
        );
        std::fs::write(&config, text).unwrap();
        Scene { dir, world, repo, config }
    }

    /// The environment of this scene: the settings file is the one it wrote.
    fn env(&self) -> impl Fn(&str) -> Option<String> + '_ {
        move |name| match name {
            "NK_REMOTE_CONFIG" => Some(self.config.display().to_string()),
            "HOME" => Some(self.dir.path().display().to_string()),
            _ => None,
        }
    }

    fn remote(&self) -> Remote {
        Remote::new(settings_in(&self.env()).unwrap().unwrap())
    }

    fn calls(&self) -> Vec<String> {
        nk_remote::testing::calls(&self.world)
    }
}

fn plain_args(repo: &Path, command: &[&str]) -> RemoteCheckArgs {
    RemoteCheckArgs { repo: repo.to_path_buf(), timeout_secs: DEFAULT_CHECK_SECS, command: command.iter().map(|s| (*s).to_string()).collect() }
}

#[test]
fn remote_checks_the_settings_are_off_without_a_file_refused_by_name_when_wrong_and_found_under_home_by_default() {
    let empty = tempfile::tempdir().unwrap();
    let home = empty.path().display().to_string();
    let off = |name: &str| (name == "HOME").then(|| home.clone());
    assert!(settings_in(&off).unwrap().is_none(), "no file: off");
    assert_eq!(settings_path(&off), empty.path().join(".alluka/engine/remote.json").display().to_string());
    assert!(off_text(&settings_path(&off)).starts_with("remote checks: off (no remote.json at "));
    std::fs::create_dir_all(empty.path().join(".alluka/engine")).unwrap();
    std::fs::write(empty.path().join(".alluka/engine/remote.json"), r#"{"program": "/bin/true", "idle_stop_minutes": 2}"#).unwrap();
    let fault = settings_in(&off).err().unwrap();
    assert!(fault.message.contains("idle_stop_minutes"), "{}", fault.message);
    // The variable moves the file.
    let moved = |name: &str| (name == "NK_REMOTE_CONFIG").then(|| "/nowhere/remote.json".to_string());
    assert!(settings_in(&moved).unwrap().is_none());
    assert_eq!(settings_path(&moved), "/nowhere/remote.json");
}

#[test]
fn remote_checks_a_run_is_wired_as_it_was_when_off_and_with_a_remote_checker_when_the_file_is_there_and_a_bad_file_stops_it_by_name() {
    let scene = Scene::new("");
    let (_, repos) = checker_for(ProcessChecker::new(), &scene.env()).unwrap();
    assert!(repos.is_some(), "a file: on");
    let empty = tempfile::tempdir().unwrap();
    let home = empty.path().display().to_string();
    let (_, none) = checker_for(ProcessChecker::new(), &|name| (name == "HOME").then(|| home.clone())).unwrap();
    assert!(none.is_none(), "no file: nothing noted");
    std::fs::write(&scene.config, r#"{"program": "/bin/true", "colour": "red"}"#).unwrap();
    let fault = checker_for(ProcessChecker::new(), &scene.env()).err().unwrap();
    assert!(fault.message.contains("`colour`"), "{}", fault.message);
}

/// Workspaces that make one folder and nothing else.
struct One(PathBuf);

impl Workspaces for One {
    fn prepare(&self, _: &RunId, _: &MissionSpec) -> Outcome<Workspace> {
        Ok(Workspace { path: self.0.clone(), branch: "b".into(), base_commit: "c".into() })
    }
    fn record(&self, _: &Workspace, _: &str) -> Outcome<Option<Change>> {
        Ok(None)
    }
    fn release(&self, _: &Workspace, _: bool) -> Outcome<()> {
        Ok(())
    }
    fn discard_changes(&self, _: &Workspace) -> Outcome<bool> {
        Ok(false)
    }
    fn tracked_changed(&self, _: &Workspace) -> Outcome<bool> {
        Ok(false)
    }
}

#[test]
fn remote_checks_a_workspace_that_is_made_is_noted_for_its_repository_so_that_its_check_goes_to_the_machine() {
    let scene = Scene::new("");
    // A copy of the repository in another place: its git folder is its own, so only the noting says which repository it is for.
    let copy = scene.dir.path().join("copy");
    std::fs::create_dir_all(&copy).unwrap();
    git(&copy, &["init", "-q", "-b", "main"]);
    std::fs::write(copy.join("a.txt"), "a\n").unwrap();
    let (checker, repos) = checker_for(ProcessChecker::new(), &scene.env()).unwrap();
    let spec = CheckSpec { name: "c".into(), argv: ["bash", "-o", "pipefail", "-c", "echo hi #remote"].iter().map(|s| (*s).to_string()).collect(), timeout_secs: 30 };
    let here = checker.run(&spec, &copy, &CancelToken::new()).unwrap();
    assert!(here.passed && here.place.is_none(), "nobody said which repository the copy is for: {here:?}");
    assert!(scene.calls().is_empty());

    let workspaces = noting(Arc::new(One(copy.clone())), repos);
    let mission = MissionSpec { title: "t".into(), repo: Some(scene.repo.clone()), base: None, allow_unchecked: false, phases: vec![] };
    workspaces.prepare(&RunId::new(1, 1), &mission).unwrap();
    let there = checker.run(&spec, &copy, &CancelToken::new()).unwrap();
    assert!(there.passed && there.place.as_deref() == Some("nk-test"), "{there:?}");

    // Wired as it was: with no repos to tell, the same workspaces come back.
    let plain: Arc<dyn Workspaces> = Arc::new(One(copy));
    assert!(Arc::ptr_eq(&noting(Arc::clone(&plain), None), &plain));
}

#[test]
fn remote_checks_the_status_says_the_machine_the_balance_the_pause_and_the_counts_and_an_account_name_never() {
    let scene = Scene::new("");
    let settings = settings_in(&scene.env()).unwrap().unwrap();
    let status = Status {
        program_found: true,
        machine: MachineState::Unknown("`colab sessions` failed (exit 1): not signed in as tester@example.com".to_string()),
        balance: Ok(12.5),
        last_use_ms: Some(1_000_000),
        paused: Some((1_000_000 + 4 * 60_000, "the tool was too slow".to_string())),
    };
    let counts = vec![(scene.repo.display().to_string(), Counts { passed_there: 4, failed_there_and_here: 1, failed_there_passed_here: 2, ran_here_after_fault: 3, failed_there_not_confirmed: 0, ran_here_busy: 2, failed_there_before_work: 7 })];
    let text = status_text(&settings, &status, &counts, 1_000_000 + 90_000);
    for word in [
        "remote checks: on (settings: ",
        "machine:       nk-test (high memory); unknown: ",
        "balance:       12.50 compute units; a machine is made only at 20.00 compute units or more",
        "last used:     1m 30s ago",
        "paused:        for 2m 30s more: the tool was too slow",
        "idle stop:     after 20 minutes unused",
        "checks: 4 passed there, 1 failed there and here, 2 failed there and passed here, 3 ran here after a fault, 7 failed there before the work (not run here), 2 ran here while another check had the machine (not a fault)",
    ] {
        assert!(text.contains(word), "{word}: {text}");
    }
    assert!(!text.contains("tester@example.com") && text.contains("<hidden>"), "{text}");
    let down = Status { machine: MachineState::Down, balance: Err("the balance could not be read".into()), last_use_ms: None, paused: None, program_found: false };
    let text = status_text(&settings, &down, &[], 5);
    assert!(text.contains("not running") && text.contains("(not found)") && text.contains("never by this nk") && text.contains("paused:        no") && text.contains("checks: none yet"), "{text}");
}

#[test]
fn remote_checks_one_word_is_the_command_as_written_and_several_words_are_quoted_one_by_one() {
    let words = |list: &[&str]| list.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    assert_eq!(shell_join(&words(&["cargo test -p x && echo done"])), "cargo test -p x && echo done");
    assert_eq!(shell_join(&words(&["cargo", "test", "-p", "x"])), "cargo test -p x");
    assert_eq!(shell_join(&words(&["echo", "it's here", ""])), "echo 'it'\\''s here' ''");
}

#[test]
fn remote_checks_nk_remote_check_runs_one_command_there_with_no_fallback_and_says_each_outcome() {
    let scene = Scene::new("");
    let remote = scene.remote();
    let cancel = CancelToken::new();
    let (text, code) = check_in(&remote, &plain_args(&scene.repo, &["echo", "hello there"]), &cancel);
    assert_eq!(code, 0, "{text}");
    assert!(text.starts_with("passed on nk-test in ") && text.contains("sent 1 of 1 file(s)") && text.ends_with("hello there"), "{text}");
    let (text, code) = check_in(&remote, &plain_args(&scene.repo, &["echo gone; exit 3"]), &cancel);
    assert_eq!(code, 1, "{text}");
    assert!(text.starts_with("failed on nk-test (exit 3) in "), "{text}");
    let (text, code) = check_in(&remote, &RemoteCheckArgs { timeout_secs: 1, ..plain_args(&scene.repo, &["sleep 20"]) }, &cancel);
    assert_eq!(code, 1, "{text}");
    assert!(text.starts_with("timed out on nk-test after 1 s"), "{text}");
    let (text, code) = check_in(&remote, &plain_args(scene.dir.path(), &["true"]), &cancel);
    assert_eq!(code, 2, "{text}");
    // The tool fails: it is said, and nothing ran here (no fallback).
    std::fs::write(scene.world.join("fail-sessions"), "").unwrap();
    let marker = scene.dir.path().join("ran-here");
    let (text, code) = check_in(&remote, &plain_args(&scene.repo, &[&format!("touch {}", marker.display())]), &cancel);
    assert_eq!(code, 1, "{text}");
    assert!(text.starts_with("nk: could not run it on nk-test: ") && !text.contains("tester@example.com"), "{text}");
    assert!(!marker.exists(), "nothing ran here");
    // A cancelled token is the cancelled exit.
    std::fs::remove_file(scene.world.join("fail-sessions")).unwrap();
    let stopped = CancelToken::new();
    stopped.cancel();
    assert_eq!(check_in(&remote, &plain_args(&scene.repo, &["true"]), &stopped).1, 130);
}

/// W8: a Ctrl-C (the token of `nk remote check`) while the command runs there ends the call, asks the machine once to end the command,
/// and is the cancelled exit; the command is gone.
#[test]
fn remote_checks_a_cancel_of_nk_remote_check_asks_the_machine_to_end_the_command_and_leaves_nothing_running() {
    let scene = Scene::new("");
    let remote = scene.remote();
    let pid_file = scene.dir.path().join("pid");
    let cancel = CancelToken::new();
    let for_thread = cancel.clone();
    let watched = pid_file.clone();
    let canceller = std::thread::spawn(move || {
        for _ in 0..800 {
            if std::fs::read_to_string(&watched).is_ok_and(|t| !t.trim().is_empty()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        for_thread.cancel();
    });
    let (text, code) = check_in(&remote, &RemoteCheckArgs { timeout_secs: 600, ..plain_args(&scene.repo, &[&format!("echo $$ > {}; sleep 60", pid_file.display())]) }, &cancel);
    canceller.join().unwrap();
    assert_eq!(code, 130, "{text}");
    assert!(text.contains("asked to end the command"), "{text}");
    assert_eq!(scene.calls().iter().filter(|c| c.as_str() == "exec-end").count(), 1, "{:?}", scene.calls());
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let mut alive = true;
    for _ in 0..200 {
        alive = Command::new("kill").args(["-0", pid.trim()]).output().is_ok_and(|o| o.status.success());
        if !alive {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(!alive, "the command is gone");
}

#[test]
fn remote_checks_the_loops_look_is_due_once_a_minute_stops_an_idle_machine_once_and_says_a_failed_stop_once() {
    let scene = Scene::new(r#", "idle_stop_minutes": 10"#);
    let remote = scene.remote();
    let (_, code) = check_in(&remote, &plain_args(&scene.repo, &["true"]), &CancelToken::new());
    assert_eq!(code, 0);
    let used = remote.state().last_use_ms().unwrap();
    let mut turns = IdleTurns::default();
    assert!(turns.due(0), "the first look is due at once");
    assert_eq!(turns.turn(&remote, used + 9 * 60_000), None, "used 9 minutes ago");
    assert!(!turns.due(used + 9 * 60_000 + 59_999) && turns.due(used + 9 * 60_000 + 60_000), "at most once a minute");
    assert_eq!(turns.turn(&remote, used + 9 * 60_000 + 30_000), None, "not looked at again within the minute");
    assert!(scene.dir.path().join("tool/world/machines/nk-test").exists());
    let said = turns.turn(&remote, used + 11 * 60_000).unwrap();
    assert_eq!(said, "stopped the machine nk-test: unused for 10 minutes");
    assert!(!scene.dir.path().join("tool/world/machines/nk-test").exists());
    assert_eq!(turns.turn(&remote, used + 13 * 60_000), None, "stopped: nothing more to say");
    assert_eq!(remote.stop_now(std::time::Duration::from_secs(2)).unwrap(), StopOutcome::NotRunning);

    // A stop that fails is said once and tried again every minute.
    let (_, code) = check_in(&remote, &plain_args(&scene.repo, &["true"]), &CancelToken::new());
    assert_eq!(code, 0);
    std::fs::write(scene.world.join("fail-stop"), "").unwrap();
    let used = remote.state().last_use_ms().unwrap();
    let mut turns = IdleTurns::default();
    let said = turns.turn(&remote, used + 11 * 60_000).unwrap();
    assert!(said.starts_with("could not stop the idle machine nk-test: ") && said.ends_with("tried again every minute") && !said.contains("tester@example.com"), "{said}");
    assert_eq!(turns.turn(&remote, used + 12 * 60_000 + 1), None, "said once");
    let stops = scene.calls().iter().filter(|c| c.as_str() == "stop").count();
    assert_eq!(stops, 3, "stopped once, then failed twice (it was tried again): {:?}", scene.calls());
    std::fs::remove_file(scene.world.join("fail-stop")).unwrap();
    assert!(turns.turn(&remote, used + 13 * 60_000 + 2).unwrap().starts_with("stopped the machine"), "and said when it works");
}

/// A `send_also` that git does not track in one repository refuses that repository's rule only. The file is
/// still read (every other repository goes remote and `nk run` starts), and `nk remote status` and `nk serve check` say which repository
/// runs its checks here and why.
#[test]
fn remote_checks_a_send_also_that_is_not_tracked_refuses_one_repository_and_status_and_the_serve_line_say_so() {
    let scene = Scene::new("");
    let other = scene.dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let text = std::fs::read_to_string(&scene.config).unwrap();
    let both = text.replace(
        &format!(r##"{{"repo": "{}", "send_when": ["#remote"]}}"##, scene.repo.display()),
        &format!(r##"{{"repo": "{}", "send_when": ["#remote"], "send_also": ["missing.ts"]}}, {{"repo": "{}", "send_when": ["#remote"]}}"##, scene.repo.display(), other.display()),
    );
    assert_ne!(both, text, "the file was changed");
    std::fs::write(&scene.config, &both).unwrap();
    let settings = nk_remote::RemoteSettings::parse(&both, &scene.config).unwrap();
    assert!(settings.repositories[0].refused.is_some() && settings.repositories[1].refused.is_none());

    let down = Status { machine: MachineState::Down, balance: Err("no".into()), last_use_ms: None, paused: None, program_found: true };
    let status = status_text(&settings, &down, &[], 5);
    assert!(status.contains("WARNING: this repository's checks run here") && status.contains("`missing.ts`") && status.contains("does not track"), "{status}");
    let line = serve_check_line(&scene.env()).unwrap();
    assert!(line.starts_with("remote checks: on; 1 repository may send checks to the machine nk-test"), "one of the two repositories is refused: {line}");
    assert!(line.contains("\nWARNING: checks of ") && line.contains("missing.ts"), "{line}");
    assert!(checker_for(nk_check::ProcessChecker::new(), &scene.env()).is_ok(), "the file is still read: nothing refuses the run");
}

#[test]
fn remote_checks_the_serve_line_and_the_idle_watch_follow_the_file() {
    let scene = Scene::new("");
    let line = serve_check_line(&scene.env()).unwrap();
    assert!(line.starts_with("remote checks: on; 1 repository may send checks to the machine nk-test; the loop stops it after 20 minutes unused"), "{line}");
    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_| {});
    let watch = start_idle_watch(&scene.env(), Arc::clone(&log)).unwrap();
    assert!(watch.is_some(), "a file: the loop looks");
    drop(watch);
    assert_eq!(Arc::strong_count(&log), 1, "W8: the look is joined when it is dropped, so nothing of it is left holding the log");
    let empty = tempfile::tempdir().unwrap();
    let home = empty.path().display().to_string();
    let off = |name: &str| (name == "HOME").then(|| home.clone());
    assert!(serve_check_line(&off).unwrap().starts_with("remote checks: off (no remote.json at "));
    assert!(start_idle_watch(&off, Arc::clone(&log)).unwrap().is_none(), "no file: no look, nothing started");
    std::fs::write(&scene.config, r#"{"program": "/bin/true", "high_memory": true}"#).unwrap();
    assert!(serve_check_line(&scene.env()).err().unwrap().contains("`high_memory`"));
    assert!(start_idle_watch(&scene.env(), log).err().unwrap().message.contains("`high_memory`"), "the loop does not start under a file that is wrong");
}

// ------------------------------------------------------------------------------------------------------------------

/// A scene's settings with `rule_more` (more JSON for its one repository: `, "never_when": ["x"]`).
fn settings_with_rule(scene: &Scene, rule_more: &str) -> Arc<nk_remote::RemoteSettings> {
    let text = format!(
        r##"{{"program": "/bin/colab", "machine": "nk-test", "repositories": [{{"repo": "{}", "send_when": ["#remote", "cargo test"]{rule_more}}}]}}"##,
        scene.repo.display()
    );
    Arc::new(nk_remote::RemoteSettings::parse(&text, &scene.config).unwrap())
}

/// Rule 4: the repository's line says each text that keeps a check here, and says nothing when there is none.
#[test]
fn room_light_and_remote_words_the_status_names_the_texts_that_keep_a_check_here() {
    let scene = Scene::new("");
    let down = Status { machine: MachineState::Down, balance: Ok(1.0), last_use_ms: None, paused: None, program_found: true };
    let with = status_text(&settings_with_rule(&scene, r#", "never_when": ["$PWD/crates/demo-roads/out", "--ignored"]"#), &down, &[], 5);
    let line = with.lines().find(|l| l.contains("sends when it holds")).unwrap();
    assert!(line.ends_with("a fail there is run here too; never when it holds `$PWD/crates/demo-roads/out`; never when it holds `--ignored`"), "{line}");
    let without = status_text(&settings_with_rule(&scene, ""), &down, &[], 5);
    let line = without.lines().find(|l| l.contains("sends when it holds")).unwrap();
    assert!(line.ends_with("a fail there is run here too") && !line.contains("never when"), "{line}");
}

/// Rule 2: the fifth count is said, and the four before it read as they did for a state written before that count existed (no such key).
#[test]
fn room_light_and_remote_words_the_status_says_the_fifth_count_and_the_four_others_as_they_were() {
    let scene = Scene::new("");
    let down = Status { machine: MachineState::Down, balance: Ok(1.0), last_use_ms: None, paused: None, program_found: true };
    let old: Counts = serde_json::from_str(r#"{"passed_there":4,"failed_there_and_here":1,"failed_there_passed_here":2,"ran_here_after_fault":3}"#).unwrap();
    assert_eq!(old.failed_there_before_work, 0, "a count file from before that count existed has no such key");
    let text = status_text(&settings_with_rule(&scene, ""), &down, &[(scene.repo.display().to_string(), old)], 5);
    assert!(text.contains("checks: 4 passed there, 1 failed there and here, 2 failed there and passed here, 3 ran here after a fault, 0 failed there before the work (not run here)"), "{text}");
    let new = Counts { failed_there_before_work: 5, ..Counts::default() };
    let text = status_text(&settings_with_rule(&scene, ""), &down, &[(scene.repo.display().to_string(), new)], 5);
    assert!(text.contains("0 ran here after a fault, 5 failed there before the work (not run here)"), "{text}");
}

/// Rule 3 in `nk remote check`: a command that names a path git ignores says so on stderr, runs here with the command's own exit code,
/// and makes no call to the machine.
#[test]
fn room_light_and_remote_words_nk_remote_check_with_a_path_that_was_not_sent_says_so_and_runs_the_command_here_with_its_exit_code() {
    let scene = Scene::new("");
    std::fs::write(scene.repo.join(".gitignore"), "/out\n").unwrap();
    std::fs::create_dir_all(scene.repo.join("out")).unwrap();
    std::fs::write(scene.repo.join("out/data.bin"), "data").unwrap();
    let remote = scene.remote();
    let room_dir = tempfile::tempdir().unwrap();
    let room = nk_room::Room::at(room_dir.path());
    let said = std::sync::Mutex::new(Vec::<String>::new());
    let say = |line: &str| said.lock().unwrap().push(line.to_string());
    let args = |command: &str| plain_args(&scene.repo, &[command]);

    let (text, code) = crate::remote::check_in_saying(&remote, &args("cat $PWD/out/data.bin; echo found-here; exit 7"), &CancelToken::new(), &say, &room);
    assert_eq!(code, 7, "the command's own exit code: {text}");
    assert!(text.starts_with("failed here (exit 7) in ") && text.contains("found-here"), "{text}");
    assert_eq!(*said.lock().unwrap(), ["check remote check names out/data.bin, which is not sent to nk-test (ignored by git): it ran here"]);
    assert!(scene.calls().is_empty(), "nothing was asked of the machine: {:?}", scene.calls());

    // A passing one is exit 0 and a path that is sent still goes to the machine.
    said.lock().unwrap().clear();
    let (text, code) = crate::remote::check_in_saying(&remote, &args("cat ./out/data.bin"), &CancelToken::new(), &say, &room);
    assert_eq!(code, 0, "{text}");
    assert!(text.starts_with("passed here in "), "{text}");
    said.lock().unwrap().clear();
    let (text, code) = crate::remote::check_in_saying(&remote, &args("cat a.txt"), &CancelToken::new(), &say, &room);
    assert_eq!(code, 0, "{text}");
    assert!(text.starts_with("passed on nk-test in "), "a tracked path goes to the machine: {text}");
    assert!(said.lock().unwrap().is_empty());
}

/// N1 of the review: `nk remote check` that runs the command here exits as `nk room run` does: the command's own code, or 128 plus the
/// signal that ended it.
#[test]
fn room_light_and_remote_words_nk_remote_check_that_runs_here_exits_128_plus_the_signal_when_a_signal_ended_the_command() {
    let scene = Scene::new("");
    std::fs::write(scene.repo.join(".gitignore"), "/out\n").unwrap();
    std::fs::create_dir_all(scene.repo.join("out")).unwrap();
    std::fs::write(scene.repo.join("out/data.bin"), "data").unwrap();
    let remote = scene.remote();
    let room_dir = tempfile::tempdir().unwrap();
    let room = nk_room::Room::at(room_dir.path());
    let said = |_: &str| {};
    for (command, code) in [("cat out/data.bin >/dev/null; kill -TERM $$", 128 + 15), ("cat out/data.bin >/dev/null; kill -KILL $$", 128 + 9), ("cat out/data.bin >/dev/null; exit 2", 2), ("cat out/data.bin >/dev/null; exit 7", 7)] {
        let (text, got) = crate::remote::check_in_saying(&remote, &plain_args(&scene.repo, &[command]), &CancelToken::new(), &said, &room);
        assert_eq!(got, code, "{command}: {text}");
        assert!(text.starts_with("failed here ("), "{command}: {text}");
    }
    assert!(scene.calls().is_empty());
}

// ------------------------------------------------------------------------------------------------------------------

/// Rule 11 (p): `nk remote status` says `checks at once: N` after the machine's line and one line for each slot (free, in use by which
/// nk, and the workspace last put there for each repository) when N is 2 or more; with 1 the text is byte for byte what it always was.
#[test]
fn the_status_says_each_slot_free_in_use_and_holding_copies_and_nothing_with_one() {
    let scene = Scene::new(r#", "checks_at_once": 2"#);
    let remote = scene.remote();
    let (text, code) = check_in(&remote, &plain_args(&scene.repo, &["echo there"]), &CancelToken::new());
    assert_eq!(code, 0, "{text}");
    let held = remote.state().try_slot(2).unwrap().expect("slot 2 is free between checks");
    let down = Status { machine: MachineState::Down, balance: Ok(1.0), last_use_ms: None, paused: None, program_found: true };
    let said = crate::remote::status_text_with_slots(remote.settings(), &down, &[], 5, &remote.slot_views());
    let lines: Vec<&str> = said.lines().collect();
    let at = lines.iter().position(|l| l.starts_with("machine:")).unwrap();
    assert_eq!(lines[at + 1], "checks at once: 2", "{said}");
    let shown = nk_remote::real(&scene.repo).display().to_string();
    assert_eq!(lines[at + 2], format!("slot 1: free; holds a copy of {}, last from {shown}", scene.repo.display()), "{said}");
    assert_eq!(lines[at + 3], format!("slot 2: in use (nk {})", std::process::id()), "{said}");
    assert!(lines[at + 4].starts_with("tool:"), "{said}");
    drop(held);
    let free = crate::remote::status_text_with_slots(remote.settings(), &down, &[], 5, &remote.slot_views());
    assert!(free.contains("\nslot 2: free\n"), "a slot that holds nothing says only that it is free: {free}");

    let alone = Scene::new("");
    let one = alone.remote();
    let text = status_text(one.settings(), &down, &[], 5);
    assert_eq!(text, crate::remote::status_text_with_slots(one.settings(), &down, &[], 5, &one.slot_views()), "with 1 there are no slots to say");
    assert!(!text.contains("checks at once") && !text.contains("slot"), "{text}");
}

/// Rule 11 (p): `nk serve check`'s line says `up to N checks at once` when N is 2 or more, and is what it was with 1.
#[test]
fn the_serve_line_says_up_to_n_checks_at_once_with_two_or_more_and_is_unchanged_with_one() {
    for (more, said) in [("", false), (r#", "checks_at_once": 1"#, false), (r#", "checks_at_once": 2"#, true), (r#", "checks_at_once": 4"#, true)] {
        let scene = Scene::new(more);
        let line = serve_check_line(&scene.env()).unwrap();
        if said {
            let n = more.trim_start_matches(r#", "checks_at_once": "#);
            assert!(line.starts_with(&format!("remote checks: on; 1 repository may send checks to the machine nk-test; up to {n} checks at once; the loop stops it after 20 minutes unused (")), "{line}");
        } else {
            assert!(line.starts_with("remote checks: on; 1 repository may send checks to the machine nk-test; the loop stops it after 20 minutes unused (") && !line.contains("at once"), "{line}");
        }
    }
}

/// Rule 11 (p): `nk remote check` takes a slot like any check, and says it on its first line and in the note of what was sent; with 1 each
/// line is what it was.
#[test]
fn nk_remote_check_says_the_slot_it_took_on_its_first_line() {
    let scene = Scene::new(r#", "checks_at_once": 2"#);
    let remote = scene.remote();
    let cancel = CancelToken::new();
    let (text, code) = check_in(&remote, &plain_args(&scene.repo, &["echo hello there"]), &cancel);
    assert_eq!(code, 0, "{text}");
    let first = text.lines().next().unwrap();
    assert!(first.starts_with("passed on nk-test (slot 1) in "), "{text}");
    assert!(text.lines().nth(1).unwrap().contains(" to nk-test (slot 1)"), "the note of what was sent names it too: {text}");
    assert!(text.ends_with("hello there"), "{text}");
    // Slot 1 is held by another check: this one takes slot 2.
    let held = remote.state().try_slot(1).unwrap().expect("free");
    let (text, code) = check_in(&remote, &plain_args(&scene.repo, &["echo gone; exit 3"]), &cancel);
    assert_eq!(code, 1, "{text}");
    assert!(text.starts_with("failed on nk-test (slot 2, exit 3) in "), "{text}");
    let (text, code) = check_in(&remote, &RemoteCheckArgs { timeout_secs: 1, ..plain_args(&scene.repo, &["sleep 20"]) }, &cancel);
    assert_eq!(code, 1, "{text}");
    assert!(text.starts_with("timed out on nk-test (slot 2) after 1 s"), "{text}");
    drop(held);
}
