//! Sending a run's patch, tested against a fake `nika` script that keeps the events it is
//! given and records every `run patch` body. Flags are files in the script's folder:
//! `old` (no `run` commands at all), `no-patch` (`run patch` is unknown, the rest works),
//! `patch-fail` (holds how many `run patch` calls still fail with an outage).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use nk_core::env::clean;
use nk_core::{MissionSpec, PhaseId, RunOutcome, Workspace};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; } >> "$dir/calls.log"
srv="$dir/server.jsonl"
held() { if [ -f "$srv" ]; then wc -l < "$srv" | tr -d ' '; else echo 0; fi; }
case "$1" in
  send) echo '{"id":"msg_new"}' ;;
  run)
    if [ -f "$dir/old" ]; then echo 'crew: unknown command "run"; run `nika help`' >&2; exit 1; fi
    case "$2" in
      create) echo '{"id":"run_t","state":"running"}' ;;
      show) echo "{\"event_count\":$(held),\"state\":\"running\"}" ;;
      append)
        in="$dir/append.in"; cat > "$in"
        h=$(held); stored=0; skipped=0
        while IFS= read -r line; do
          seq=$(printf '%s' "$line" | sed -n 's/^{"seq":\([0-9]*\),.*/\1/p')
          if [ "$seq" -le "$h" ]; then skipped=$((skipped+1))
          elif [ "$seq" -eq $((h+1)) ]; then printf '%s\n' "$line" >> "$srv"; h=$((h+1)); stored=$((stored+1))
          else echo "crew: conflict: gap: the run holds events up to $h, send again from $((h+1))" >&2; exit 1
          fi
        done < "$in"
        echo "{\"run\":\"run_t\",\"appended\":$stored,\"skipped\":$skipped,\"batches\":1}" ;;
      patch)
        cat > "$dir/patch.in"
        if [ -f "$dir/no-patch" ]; then echo 'crew: unknown run command "patch"; use create, append, show or events' >&2; exit 1; fi
        if [ -f "$dir/patch-fail" ]; then
          n=$(cat "$dir/patch-fail")
          if [ "${n:-0}" -gt 0 ]; then echo $((n-1)) > "$dir/patch-fail"; echo 'crew: cannot reach the server' >&2; exit 1; fi
        fi
        echo PATCH >> "$dir/patches.log"; cat "$dir/patch.in" >> "$dir/patches.log"
        echo '{"run":"run_t","bytes":1}' ;;
      delivered) echo '{"run":"run_t"}' ;;
      *) echo '{}' ;;
    esac ;;
  *) echo '{}' ;;
esac
"#;

struct Fake {
    dir: TempDir,
}

impl Fake {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("crew");
        std::fs::write(&script, SCRIPT).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn config(&self) -> NikaConfig {
        let mut config = NikaConfig::new(self.dir.path().join("crew"), "#runs");
        config.upload_pause = Duration::from_millis(10);
        config.upload_tries = 3;
        config
    }

    fn link(&self, source: PatchSource) -> NikaLink {
        NikaLink::new(self.config().with_patch_source(source)).unwrap()
    }

    fn set(&self, flag: &str, contents: &str) {
        std::fs::write(self.dir.path().join(flag), contents).unwrap();
    }

    fn clear(&self, flag: &str) {
        let _ = std::fs::remove_file(self.dir.path().join(flag));
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default();
        raw.split('\x1e')
            .filter(|record| !record.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record.split('\x1f').map(str::to_string).collect();
                args.pop();
                args
            })
            .collect()
    }

    fn run_calls(&self, what: &str) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some("run") && c.get(1).map(String::as_str) == Some(what)).collect()
    }

    /// The body of every `run patch` the fake accepted, in order.
    fn patches(&self) -> Vec<String> {
        let raw = std::fs::read_to_string(self.dir.path().join("patches.log")).unwrap_or_default();
        raw.split("PATCH\n").filter(|b| !b.is_empty()).map(str::to_string).collect()
    }

    /// How many events the fake server holds.
    fn stored_events(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("server.jsonl")).unwrap_or_default().lines().count()
    }
}

fn run_id() -> RunId {
    RunId::from("run_t")
}

fn ev(seq: u64, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 * seq, run: run_id(), phase: Some(PhaseId::from("build")), attempt: Some(1), kind }
}

fn started() -> Event {
    let spec = MissionSpec { title: "T".into(), repo: Some("/the/repo".into()), base: None, allow_unchecked: true, phases: vec![] };
    ev(1, EventKind::RunStarted { title: "T".into(), repo: Some("/the/repo".into()), phases: vec!["build".into()], spec, effort_recorded: false })
}

fn workspace_ready(seq: u64, branch: &str) -> Event {
    ev(seq, EventKind::WorkspaceReady { path: "/wt/run_t".into(), branch: branch.into(), base_commit: "abc123".into() })
}

fn change(seq: u64) -> Event {
    ev(seq, EventKind::ChangeRecorded { commit: format!("c{seq}"), files_changed: 1, insertions: 1, deletions: 0 })
}

fn finished(seq: u64) -> Event {
    ev(seq, EventKind::RunFinished { outcome: RunOutcome::Accepted })
}

fn report(link: &NikaLink, events: &[Event]) {
    for event in events {
        link.on_event(event);
    }
}

/// A source that answers `diff --git a/f b/f\n+version N\n` for its Nth call, and keeps what it was asked.
fn counting_source() -> (PatchSource, Arc<Mutex<Vec<PatchRequest>>>) {
    let asked = Arc::new(Mutex::new(Vec::<PatchRequest>::new()));
    let seen = Arc::clone(&asked);
    let source: PatchSource = Arc::new(move |request: &PatchRequest| {
        let mut asked = seen.lock().unwrap();
        asked.push(request.clone());
        let n = asked.len();
        Ok(PatchDiff { diff: format!("diff --git a/f b/f\n+version {n}\n").into_bytes(), cut: false, files_left_out: 0 })
    });
    (source, asked)
}

#[test]
fn a_patch_is_sent_after_each_recorded_change_and_once_more_when_the_run_finishes() {
    let fake = Fake::new();
    let (source, asked) = counting_source();
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    link.flush();
    report(&link, &[change(4)]);
    link.flush();
    report(&link, &[finished(5)]);
    link.flush();

    assert_eq!(
        fake.patches(),
        ["diff --git a/f b/f\n+version 1\n", "diff --git a/f b/f\n+version 2\n", "diff --git a/f b/f\n+version 3\n"],
        "one after each change and one at the end, each the newest at the time"
    );
    let calls = fake.calls();
    let create = calls.iter().position(|c| c.get(1).map(String::as_str) == Some("create")).expect("run created");
    let first_patch = calls.iter().position(|c| c.get(1).map(String::as_str) == Some("patch")).expect("patch sent");
    assert!(create < first_patch, "the run exists on the server before its patch is sent");
    assert_eq!(fake.run_calls("patch")[0], ["run", "patch", "run_t"]);
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());

    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 3);
    assert_eq!(asked[0].run, run_id());
    assert_eq!(asked[0].repo.as_deref(), Some(Path::new("/the/repo")));
    assert_eq!(asked[0].workspace, Workspace { path: "/wt/run_t".into(), branch: "nk/run_t".into(), base_commit: "abc123".into() });
}

#[test]
fn a_patch_that_is_waiting_when_a_newer_one_arrives_is_dropped() {
    let fake = Fake::new();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(entered_tx);
    let go_rx = Mutex::new(go_rx);
    let count = Arc::new(Mutex::new(0u32));
    let counted = Arc::clone(&count);
    let source: PatchSource = Arc::new(move |_request: &PatchRequest| {
        let n = {
            let mut count = counted.lock().unwrap();
            *count += 1;
            *count
        };
        if n == 1 {
            entered_tx.lock().unwrap().send(()).unwrap();
            go_rx.lock().unwrap().recv().unwrap();
        }
        Ok(PatchDiff { diff: format!("diff --git a/f b/f\n+version {n}\n").into_bytes(), cut: false, files_left_out: 0 })
    });
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    entered_rx.recv_timeout(Duration::from_secs(20)).expect("the first patch is being made");
    // Two more changes and the end arrive while the first patch is still being made.
    report(&link, &[change(4), change(5), finished(6)]);
    go_tx.send(()).unwrap();
    link.flush();

    assert_eq!(*count.lock().unwrap(), 2, "the three waiting requests were answered once, not three times");
    let patches = fake.patches();
    assert_eq!(patches.len(), 2, "{patches:?}");
    assert!(patches[1].contains("+version 2"), "the second one is the newest: {patches:?}");
}

#[test]
fn a_failed_patch_is_tried_again_with_the_newest_diff_and_nothing_is_lost() {
    let fake = Fake::new();
    fake.set("patch-fail", "2");
    let (source, asked) = counting_source();
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3), finished(4)]);
    link.flush();

    assert_eq!(fake.run_calls("patch").len(), 3, "two outages, then it went through");
    assert_eq!(fake.patches(), ["diff --git a/f b/f\n+version 3\n"], "the diff is made again on every try, so the newest is what arrives");
    assert_eq!(asked.lock().unwrap().len(), 3);
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());
}

#[test]
fn a_patch_that_cannot_be_sent_is_named_in_the_warnings_and_goes_on_the_next_flush() {
    let fake = Fake::new();
    fake.set("patch-fail", "1000");
    let (source, _) = counting_source();
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3), finished(4)]);
    link.flush();

    assert!(fake.patches().is_empty());
    let warnings = link.warnings();
    let said = warnings.iter().find(|w| w.contains("as a patch")).unwrap_or_else(|| panic!("{warnings:?}"));
    assert!(said.contains("cannot reach the server"), "{said}");
    assert!(said.contains("git -C /the/repo diff --binary abc123..nk/run_t | nika run patch run_t"), "{said}");
    assert!(warnings.iter().all(|w| !w.contains("events of")), "every event did arrive, so only the patch is named: {warnings:?}");

    fake.clear("patch-fail");
    link.flush();
    assert_eq!(fake.patches().len(), 1, "a later flush tries again and it goes through");
}

#[test]
fn a_nika_that_has_runs_but_no_patch_command_switches_patches_off_with_one_warning() {
    let fake = Fake::new();
    fake.set("no-patch", "");
    let (source, _) = counting_source();
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    link.flush();
    report(&link, &[change(4), finished(5)]);
    link.flush();

    assert_eq!(fake.run_calls("patch").len(), 1, "one try, then patches are off for the run");
    let warnings = link.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("no `run patch` command") && warnings[0].contains("too old"), "{warnings:?}");
    assert!(link.last_error().is_none(), "an old program is not an outage");
    assert_eq!(fake.stored_events(), 5, "events keep going");
}

#[test]
fn a_nika_with_no_run_commands_at_all_gets_one_warning_and_no_patch_call() {
    let fake = Fake::new();
    fake.set("old", "");
    let (source, asked) = counting_source();
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3), finished(4)]);
    link.flush();

    let warnings = link.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("too old"), "{warnings:?}");
    assert!(fake.run_calls("patch").is_empty());
    assert!(asked.lock().unwrap().is_empty(), "the source is not even asked");
}

#[test]
fn an_empty_diff_is_not_sent_and_a_run_with_no_commits_sends_nothing() {
    let fake = Fake::new();
    let asked = Arc::new(Mutex::new(0u32));
    let counted = Arc::clone(&asked);
    let source: PatchSource = Arc::new(move |_request: &PatchRequest| {
        *counted.lock().unwrap() += 1;
        Ok(PatchDiff { diff: Vec::new(), cut: false, files_left_out: 0 })
    });
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), finished(3)]);
    link.flush();
    assert_eq!(*asked.lock().unwrap(), 1, "asked at the end of the run");
    assert!(fake.run_calls("patch").is_empty(), "an empty diff is not sent");
    assert!(link.warnings().is_empty());
}

#[test]
fn a_cut_diff_is_sent_with_a_first_line_that_says_so() {
    let fake = Fake::new();
    let source: PatchSource = Arc::new(|_request: &PatchRequest| Ok(PatchDiff { diff: b"diff --git a/f b/f\n+kept\n".to_vec(), cut: true, files_left_out: 4 }));
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    link.flush();

    let patches = fake.patches();
    assert_eq!(patches.len(), 1);
    let (first, rest) = patches[0].split_once('\n').unwrap();
    assert!(first.starts_with("# This patch was cut") && first.contains("4 more files"), "{first}");
    assert_eq!(rest, "diff --git a/f b/f\n+kept\n");
}

#[test]
fn a_run_with_no_workspace_or_with_uploading_off_never_asks_the_source() {
    let fake = Fake::new();
    let (source, asked) = counting_source();
    // A mission with no repository: the workspace has no branch.
    let link = fake.link(Arc::clone(&source));
    report(&link, &[started(), workspace_ready(2, ""), change(3), finished(4)]);
    link.flush();
    drop(link);
    assert!(asked.lock().unwrap().is_empty());
    assert!(fake.run_calls("patch").is_empty());

    let quiet = Fake::new();
    let link = NikaLink::new(quiet.config().without_upload().with_patch_source(source)).unwrap();
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3), finished(4)]);
    link.flush();
    drop(link);
    assert!(asked.lock().unwrap().is_empty(), "with uploading off there is no patch either");
    assert!(quiet.run_calls("create").is_empty() && quiet.run_calls("patch").is_empty());
}

#[test]
fn a_source_that_cannot_work_is_said_once_and_does_not_stop_the_run_or_the_events() {
    let fake = Fake::new();
    let source: PatchSource = Arc::new(|_request: &PatchRequest| Err(Fault::invalid("the workspace is gone and the run has no repository")));
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    link.flush();
    report(&link, &[finished(4)]);
    link.flush();

    let warnings = link.warnings();
    assert_eq!(warnings.len(), 1, "said once: {warnings:?}");
    assert!(warnings[0].contains("is not sent to Nanika") && warnings[0].contains("workspace is gone"), "{warnings:?}");
    assert!(fake.run_calls("patch").is_empty());
    assert_eq!(fake.stored_events(), 4, "the events went up regardless");
}

#[test]
fn a_source_that_panics_is_a_failure_to_retry_not_the_end_of_the_link() {
    let fake = Fake::new();
    let tries = Arc::new(Mutex::new(0u32));
    let counted = Arc::clone(&tries);
    let source: PatchSource = Arc::new(move |_request: &PatchRequest| {
        let n = {
            let mut tries = counted.lock().unwrap();
            *tries += 1;
            *tries
        };
        assert!(n > 1, "the first call panics");
        Ok(PatchDiff { diff: b"diff --git a/f b/f\n+ok\n".to_vec(), cut: false, files_left_out: 0 })
    });
    let link = fake.link(source);
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    link.flush();
    assert_eq!(fake.patches(), ["diff --git a/f b/f\n+ok\n"]);
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());
}

#[test]
fn a_waiting_patch_retry_never_holds_up_posts_or_questions() {
    let fake = Fake::new();
    fake.set("patch-fail", "1000");
    let mut config = fake.config();
    config.upload_pause = Duration::from_secs(60);
    // One try at the end, so dropping the link at the end of the test does not sit out the pause.
    config.upload_tries = 1;
    let (source, _) = counting_source();
    let link = NikaLink::new(config.with_patch_source(source)).unwrap();
    report(&link, &[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    // The first patch fails at once and the link now sits out a 60 second pause.
    let begun = Instant::now();
    link.sync_posts();
    report(&link, &[ev(4, EventKind::Note { level: nk_core::Level::Info, message: "later".into() })]);
    link.sync_posts();
    assert!(begun.elapsed() < Duration::from_secs(10), "{:?}", begun.elapsed());
    assert!(fake.calls().iter().any(|c| c[0] == "send"), "the thread messages were posted");
}

#[test]
fn recording_a_delivery_runs_nika_run_delivered_with_what_is_known() {
    let fake = Fake::new();
    let cli = NikaCli::new(fake.dir.path().join("crew"), None, None, Duration::from_secs(10));
    cli.record_delivery(&run_id(), DeliveryHow::Patch, None, None).unwrap();
    cli.record_delivery(&run_id(), DeliveryHow::Merge, Some("main"), None).unwrap();
    cli.record_delivery(&run_id(), DeliveryHow::PullRequest, Some("main"), Some(&clean("https://example.test/pr/7"))).unwrap();
    assert_eq!(
        fake.run_calls("delivered"),
        [
            vec!["run", "delivered", "run_t", "--how", "patch"],
            vec!["run", "delivered", "run_t", "--how", "merge", "--target", "main"],
            vec!["run", "delivered", "run_t", "--how", "pull_request", "--target", "main", "--address", "https://example.test/pr/7"],
        ]
    );
    fake.set("old", "");
    let refused = cli.record_delivery(&run_id(), DeliveryHow::Patch, None, None).unwrap_err();
    assert!(refused.message.contains("unknown command"), "{refused}");
}

#[test]
fn the_address_of_a_delivery_has_a_secret_in_its_query_masked_before_it_is_sent() {
    let fake = Fake::new();
    let cli = NikaCli::new(fake.dir.path().join("crew"), None, None, Duration::from_secs(10));
    // `gh pr create` printed an address with a token in its query: it is recorded without the value.
    cli.record_delivery(&run_id(), DeliveryHow::PullRequest, Some("main"), Some(&clean("https://forge.example/pr/7?token=abc&page=2"))).unwrap();
    let call = &fake.run_calls("delivered")[0];
    assert!(call.contains(&"https://forge.example/pr/7?token=[redacted]&page=2".to_string()), "{call:?}");
    assert!(!call.iter().any(|arg| arg.contains("token=abc")), "{call:?}");
}

#[test]
fn a_run_joined_part_way_sends_the_patch_of_a_change_recorded_before_the_link_came() {
    // A restart gives the link the run's log, not the events one by one: the
    // process that wrote them died before the patch was sent.
    let fake = Fake::new();
    let (source, asked) = counting_source();
    let link = fake.link(source);

    link.catch_up(&[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    link.flush();

    assert_eq!(fake.patches(), ["diff --git a/f b/f\n+version 1\n"], "the patch of the recorded change was sent");
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].workspace.branch, "nk/run_t");
    assert_eq!(asked[0].repo.as_deref(), Some(std::path::Path::new("/the/repo")), "and the link knows the run's repository");
}

#[test]
fn a_run_joined_part_way_with_no_recorded_change_sends_no_patch_and_with_no_source_warns_of_none() {
    let fake = Fake::new();
    let (source, asked) = counting_source();
    let link = fake.link(source);
    link.catch_up(&[started(), workspace_ready(2, "nk/run_t")]);
    link.flush();
    assert!(fake.patches().is_empty() && asked.lock().unwrap().is_empty(), "nothing was recorded");

    // A link with no patch source has nothing to send and nothing to warn about.
    let fake = Fake::new();
    let plain = NikaLink::new(fake.config()).unwrap();
    plain.catch_up(&[started(), workspace_ready(2, "nk/run_t"), change(3)]);
    plain.flush();
    assert!(fake.patches().is_empty());
    assert!(plain.warnings().iter().all(|w| !w.contains("patch")), "{:?}", plain.warnings());
}

#[test]
fn a_run_joined_part_way_whose_log_ends_sends_one_patch() {
    let fake = Fake::new();
    let (source, _asked) = counting_source();
    let link = fake.link(source);
    link.catch_up(&[started(), workspace_ready(2, "nk/run_t"), change(3), finished(4)]);
    link.flush();
    assert_eq!(fake.patches().len(), 1, "{:?}", fake.patches());
}
