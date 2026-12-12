//! What a delivery writes into a repository is written one delivery at a time across
//! processes, under the repository's own file lock. The other process is this same test program,
//! asked for one function (`child_deliver`), which does nothing without its variables.

use super::*;
use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::time::Instant;

fn settings_for_child() -> Settings {
    Settings {
        env: vec![("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()), ("GIT_CONFIG_NOSYSTEM".into(), "1".into())],
        timeout: Duration::from_secs(30),
        allow_repeat: true,
        ..Settings::default()
    }
}

/// Helper, not a test: delivers the run whose log is named in its environment as a squash merge
/// into `main`, and says `landed <commit>` or `refused <why>`.
#[test]
fn child_deliver() {
    let Some(events) = std::env::var_os("NK_W36_EVENTS") else { return };
    // Says it is on its way, before it plans or applies anything.
    println!("ready");
    let settings = settings_for_child();
    let mode = Mode::Merge { style: MergeStyle::Squash, target: Some("main".into()) };
    let done = plan(Path::new(&events), mode, &settings).and_then(|delivery| delivery.apply());
    match done {
        Ok(delivered) => println!("landed {}", delivered.commit.unwrap_or_default()),
        Err(fault) => println!("refused {}", fault.message.replace('\n', " ")),
    }
}

fn deliverer(events: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "tests::repo_lock_cases::child_deliver", "--nocapture", "--test-threads=1"])
        .env("NK_W36_EVENTS", events)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn outcome(output: &str) -> String {
    // The harness puts its own words before what a test prints, on the same line.
    output.lines().find_map(|line| ["landed ", "refused "].iter().find_map(|word| line.find(word).map(|at| line[at..].trim().to_string()))).unwrap_or_default()
}

/// Starts a delivering process and waits (up to 30 s) until it has said that it is about to ask for the repository, which it does
/// before `plan` and `apply`. The caller owns the child.
fn started_deliverer(events: &Path) -> (std::process::Child, BufReader<std::process::ChildStdout>) {
    let mut child = deliverer(events).spawn().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let started = Instant::now();
    let mut line = String::new();
    while !line.contains("ready") {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0 && started.elapsed() < Duration::from_secs(30), "the delivering process never started");
    }
    (child, reader)
}

#[test]
fn two_deliveries_into_one_branch_from_two_processes_one_lands_and_the_other_changes_nothing() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    // The repository's lock is held while both processes start and say they are ready, so that the two deliveries are in the
    // lock's queue together whatever the speed of the Mac: one is let in first and the other finds the branch as it left it.
    // Without the lock both would plan the same merge and the second would move the branch again.
    let held = nk_git::lock_repository(&fx.repo, Duration::from_secs(5)).unwrap();
    let (first, first_out) = started_deliverer(&events);
    let (second, second_out) = started_deliverer(&events);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(git(&fx.repo, &["rev-parse", "main"]), fx.base, "nothing landed while the lock was held");
    drop(held);
    let said: Vec<String> = [(first, first_out), (second, second_out)]
        .into_iter()
        .map(|(child, mut out)| {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut out, &mut text).unwrap();
            let _ = child.wait_with_output();
            outcome(&text)
        })
        .collect();
    let landed: Vec<&String> = said.iter().filter(|s| s.starts_with("landed ")).collect();
    let refused: Vec<&String> = said.iter().filter(|s| s.starts_with("refused ")).collect();
    assert_eq!((landed.len(), refused.len()), (1, 1), "one lands and one is refused: {said:?}");
    assert!(refused[0].contains("already has this work"), "the second sees the branch as the first left it: {said:?}");
    assert_eq!(git(&fx.repo, &["rev-list", "--count", &format!("{}..main", fx.base)]), "1", "the branch got one commit, not two");
    assert_eq!(git(&fx.repo, &["rev-parse", "main"]), landed[0].trim_start_matches("landed "), "and it is the one that landed");
}

#[test]
fn a_delivery_waits_while_another_process_holds_the_repository_and_goes_on_when_it_lets_go() {
    let fx = Fx::with_run();
    let events = fx.accepted();
    let held = nk_git::lock_repository(&fx.repo, Duration::from_secs(5)).unwrap();
    let (mut child, ready) = started_deliverer(&events);
    // The process has said it is on its way (not merely started); then it has the time a delivery that is not held needs.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none(), "the delivery waits for the lock");
    assert_eq!(git(&fx.repo, &["rev-parse", "main"]), fx.base, "and has changed nothing");
    drop(held);
    let mut lines = ready;
    let started = Instant::now();
    let mut said = String::new();
    let mut line = String::new();
    while started.elapsed() < Duration::from_secs(30) && lines.read_line(&mut line).unwrap() > 0 {
        said.push_str(&line);
        line.clear();
    }
    let _ = child.wait();
    assert!(outcome(&said).starts_with("landed "), "it went on once the lock was free: {said}");
    assert_ne!(git(&fx.repo, &["rev-parse", "main"]), fx.base);
}

/// The pull-request plan fetches the target branch, which writes `refs/remotes/...` here: it takes the repository's lock (W3). A lock
/// that is held past the wait is a warning, as a fetch that fails is, and the plan goes on with the copy that is here.
#[test]
fn the_pull_request_plan_fetches_under_the_repositorys_lock_and_a_held_lock_is_a_warning_not_a_failure() {
    let fx = Fx::with_run();
    let _bare = fx.add_remote();
    let mut settings = fx.settings_with_gh();
    settings.lock_wait = Duration::from_millis(300);
    let events = fx.accepted();
    let held = nk_git::lock_repository(&fx.repo, Duration::from_secs(5)).unwrap();
    let began = Instant::now();
    let held_plan = plan(&events, fx.pr_mode(), &settings).unwrap();
    let waited = began.elapsed();
    drop(held);
    assert!(waited >= Duration::from_millis(300), "the fetch waited for the lock before it gave up: {waited:?}");
    assert!(
        held_plan.warnings.iter().any(|w| w.contains("did not fetch main from origin") && w.contains(&format!("process {}", std::process::id()))),
        "the plan says it did not fetch and who held the repository: {:?}",
        held_plan.warnings
    );
    // With the lock free the same plan fetches and says nothing about it.
    let free_plan = plan(&events, fx.pr_mode(), &settings).unwrap();
    assert!(!free_plan.warnings.iter().any(|w| w.contains("fetch")), "{:?}", free_plan.warnings);
}

/// The push of a pull request does not hold the repository's lock (W2): it talks to the network and can take longer than another
/// `nk` waits. With the lock held by someone else the push still goes through.
#[test]
fn the_push_of_a_pull_request_does_not_wait_for_the_repositorys_lock() {
    let fx = Fx::with_run();
    let bare = fx.add_remote();
    let events = fx.accepted();
    let mut settings = fx.settings_with_gh();
    settings.lock_wait = Duration::from_millis(200);
    let delivery = plan(&events, fx.pr_mode(), &settings).unwrap();
    let held = nk_git::lock_repository(&fx.repo, Duration::from_secs(5)).unwrap();
    let done = delivery.apply();
    drop(held);
    let done = done.unwrap_or_else(|fault| panic!("a held lock stopped the push: {fault}"));
    assert_eq!(done.pull_request.as_deref(), Some(PR_URL));
    assert!(branch_on_remote(&bare, &pr_name()).is_some(), "the branch was pushed");
}

#[test]
fn a_delivery_that_cannot_get_the_repository_in_time_is_a_fault_naming_the_holder_and_changes_nothing() {
    let fx = Fx::with_run();
    let mut settings = fx.settings();
    settings.lock_wait = Duration::from_millis(300);
    let events = fx.accepted();
    let delivery = plan(&events, fx.merge_mode(MergeStyle::Squash), &settings).unwrap();
    let held = nk_git::lock_repository(&fx.repo, Duration::from_secs(5)).unwrap();
    let started = Instant::now();
    let fault = delivery.apply().unwrap_err();
    assert!(started.elapsed() >= Duration::from_millis(300), "it waited for the limit");
    assert!(fault.message.contains(&format!("process {}", std::process::id())), "it names the holder: {}", fault.message);
    drop(held);
    assert_eq!(git(&fx.repo, &["rev-parse", "main"]), fx.base, "main did not move");
    assert!(!events.parent().unwrap().join(DELIVERY_FILE).exists(), "and nothing was recorded");
}
