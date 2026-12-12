//! The two questions an agent puts to Nanika about stopping a run, "not available"
//! told apart from "failed", the end of a run whose agent can no longer see it (one batch, once), a
//! link that joins a run part-way (it asks Nanika what it holds and sends from there; a run Nanika
//! answers "run not found" is made first), and a withdraw that has a short limit of its own.
//!
//! The fake `nika` is a small script whose answers are chosen by flag files in its folder:
//! `control.json` is what `run control` prints, `control-exit4`, `control-old`, `control-refused`
//! and `control-hang` make it fail in the four ways a real one can, `seen-exit4` does the same for
//! `run stop-seen`, `append-down` makes every append fail with an outage, and `unseen-run` makes the
//! fake behave like the server does for a run its agent can no longer see: an append is taken only
//! when it newly stores `run_finished` (and prints nothing), anything else, a batch that jumps ahead
//! and `run show` included, is "run not found". For a run it shows, the fake refuses a gap as the
//! real server does: a conflict that says how far it holds. It skips events it already holds.
//! `fresh` makes it a server that never heard of the run: `run show` and `run append` answer "run
//! not found" until a `run create` made it (the fake keeps a file `made`), and `create-refused` makes
//! `run create` answer that the run exists already (it belongs to someone this agent cannot see).

use super::*;
use nk_core::{MissionSpec, PhaseId, RunOutcome};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;
use tempfile::TempDir;

const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; } >> "$dir/calls.log"
srv="$dir/server.jsonl"
held() { if [ -f "$srv" ]; then wc -l < "$srv" | tr -d ' '; else echo 0; fi; }
seq_of() { printf '%s' "$1" | sed -n 's/.*"seq":\([0-9]*\).*/\1/p'; }
case "$1" in
  send) echo '{"id":"msg_new"}' ;;
  ask) echo apr_1 >&2; exec sleep 30 ;;
  approvals)
    if [ -f "$dir/withdraw-hang" ]; then exec sleep 30; fi
    echo '{}' ;;
  run)
    case "$2" in
      control)
        if [ -f "$dir/control-exit4" ]; then echo 'crew: this server does not know "run control": it is older than this nika, so it cannot do that yet' >&2; exit 4; fi
        if [ -f "$dir/control-old" ]; then echo 'crew: unknown run command "control"; use create, append, show, events, patch, delivered or place' >&2; exit 1; fi
        if [ -f "$dir/control-refused" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        if [ -f "$dir/control-hang" ]; then exec sleep 30; fi
        cat "$dir/control.json" ;;
      stop-seen)
        if [ -f "$dir/seen-exit4" ]; then echo 'crew: this server does not know "run stop-seen": it is older than this nika, so it cannot do that yet' >&2; exit 4; fi
        if [ -f "$dir/seen-refused" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        if [ -f "$dir/unseen-run" ]; then echo 'crew: this agent can no longer see the run, so nothing more is shown' >&2; fi ;;
      create)
        if [ -f "$dir/create-refused" ]; then echo 'crew: conflict: a run with this id exists already' >&2; exit 1; fi
        touch "$dir/made"
        echo '{"id":"run_t","state":"running"}' ;;
      show)
        if [ -f "$dir/unseen-run" ] || [ -f "$dir/gone" ]; then echo 'crew: run not found' >&2; exit 1; fi
        if [ -f "$dir/fresh" ] && [ ! -f "$dir/made" ]; then echo 'crew: run not found' >&2; exit 1; fi
        echo "{\"event_count\":$(held),\"state\":\"running\"}" ;;
      append)
        in="$dir/append.in"; cat > "$in"
        echo BATCH >> "$dir/appended.log"; cat "$in" >> "$dir/appended.log"
        if [ -f "$dir/append-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        if [ -f "$dir/notfound" ]; then echo 'crew: run not found' >&2; exit 1; fi
        if [ -f "$dir/fresh" ] && [ ! -f "$dir/made" ]; then echo 'crew: run not found' >&2; exit 1; fi
        h=$(held)
        first=$(seq_of "$(head -n 1 "$in")")
        if [ -f "$dir/unseen-run" ]; then
          if [ -n "$first" ] && [ "$first" -gt $((h+1)) ]; then echo 'crew: run not found' >&2; exit 1; fi
          if grep -q '"type":"run_finished"' "$in" && [ ! -f "$dir/ended" ]; then
            touch "$dir/ended"
            while IFS= read -r line; do s=$(seq_of "$line"); if [ "$s" -gt "$h" ]; then printf '%s\n' "$line" >> "$srv"; h=$((h+1)); fi; done < "$in"
            exit 0
          fi
          echo 'crew: run not found' >&2; exit 1
        fi
        if [ -n "$first" ] && [ "$first" -gt $((h+1)) ]; then echo "crew: conflict: gap: the run holds events up to $h, send again from $((h+1))" >&2; exit 1; fi
        stored=0; skipped=0
        while IFS= read -r line; do
          s=$(seq_of "$line")
          if [ "$s" -le "$h" ]; then skipped=$((skipped+1)); else printf '%s\n' "$line" >> "$srv"; h=$((h+1)); stored=$((stored+1)); fi
        done < "$in"
        echo "{\"run\":\"run_t\",\"appended\":$stored,\"skipped\":$skipped,\"batches\":1}" ;;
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
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let script = dir.path().join("crew");
        std::fs::write(&script, SCRIPT).unwrap_or_else(|e| panic!("{e}"));
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
        Self { dir }
    }

    fn cli(&self) -> NikaCli {
        NikaCli::new(self.dir.path().join("crew"), None, None, Duration::from_secs(30))
    }

    fn link(&self) -> NikaLink {
        let mut config = NikaConfig::new(self.dir.path().join("crew"), "#runs");
        config.upload_pause = Duration::from_millis(10);
        config.upload_tries = 3;
        NikaLink::new(config).unwrap_or_else(|e| panic!("{e}"))
    }

    fn set(&self, flag: &str, contents: &str) {
        std::fs::write(self.dir.path().join(flag), contents).unwrap_or_else(|e| panic!("{e}"));
    }

    fn clear(&self, flag: &str) {
        let _ = std::fs::remove_file(self.dir.path().join(flag));
    }

    /// The server already holds events 1 to `n` of the run.
    fn holds(&self, n: u64) {
        let lines: Vec<String> = (1..=n).map(|seq| format!("{{\"seq\":{seq}}}")).collect();
        self.set("server.jsonl", &format!("{}\n", lines.join("\n")));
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

    fn stored_seqs(&self) -> Vec<u64> {
        let raw = std::fs::read_to_string(self.dir.path().join("server.jsonl")).unwrap_or_default();
        raw.lines().map(|l| serde_json::from_str::<Value>(l).ok().and_then(|v| v["seq"].as_u64()).unwrap_or(0)).collect()
    }

    /// The `seq` of each event in each `run append` the fake saw.
    fn appended_batches(&self) -> Vec<Vec<u64>> {
        let raw = std::fs::read_to_string(self.dir.path().join("appended.log")).unwrap_or_default();
        raw.split("BATCH\n")
            .filter(|b| !b.is_empty())
            .map(|b| b.lines().map(|l| serde_json::from_str::<Value>(l).ok().and_then(|v| v["seq"].as_u64()).unwrap_or(0)).collect())
            .collect()
    }
}

fn ev(seq: u64, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 * seq, run: RunId::from("run_t"), phase: Some(PhaseId::from("build")), attempt: None, kind }
}

fn started() -> Event {
    let spec = MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    ev(1, EventKind::RunStarted { title: "T".into(), repo: None, phases: vec!["build".into()], spec, effort_recorded: false })
}

fn text(seq: u64) -> Event {
    ev(seq, EventKind::WorkerText { text: "working".into() })
}

fn finished(seq: u64) -> Event {
    ev(seq, EventKind::RunFinished { outcome: RunOutcome::Cancelled })
}

/// The log of a run that died after `n` events: the first is the start, the rest are chatter.
fn log_of(n: u64) -> Vec<Event> {
    std::iter::once(started()).chain((2..=n).map(text)).collect()
}

fn report(link: &NikaLink, events: &[Event]) {
    for event in events {
        link.on_event(event);
    }
}

fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ------------------------------------------------------------------------ item 1

#[test]
fn control_runs_run_control_json_and_reads_every_stop_it_lists() {
    let fake = Fake::new();
    fake.set(
        "control.json",
        r#"{"stops":[{"run_id":"run_a","task_id":"task_1","by":"mem_joan","by_username":"joan","at":5},{"run_id":"run_b","at":9,"seen_at":10}]}"#,
    );
    let control = fake.cli().control().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(fake.run_calls("control"), [["run", "control", "--json"]]);
    assert_eq!(control.stops.len(), 2);
    assert_eq!((control.stops[0].run_id.as_str(), control.stops[0].task_id.as_deref(), control.stops[0].username()), ("run_a", Some("task_1"), Some("joan")));
    assert_eq!((control.stops[1].run_id.as_str(), control.stops[1].task_id.as_deref(), control.stops[1].username(), control.stops[1].seen_at), ("run_b", None, None, Some(10)));
}

#[test]
fn nothing_asked_is_an_empty_list_and_stop_seen_runs_run_stop_seen_with_the_run() {
    let fake = Fake::new();
    fake.set("control.json", "{}\n");
    assert_eq!(fake.cli().control().unwrap_or_else(|e| panic!("{e}")), AgentControl::default());
    assert_eq!(fake.cli().stop_seen("run_a"), Ok(()));
    assert_eq!(fake.run_calls("stop-seen"), [["run", "stop-seen", "run_a"]]);
}

// ----------------------------------------------------------------------- item 10

#[test]
fn exit_status_4_and_an_older_nikas_usage_error_are_not_available_on_any_call() {
    let fake = Fake::new();
    fake.set("control-exit4", "");
    assert!(matches!(fake.cli().control(), Err(ControlError::NotAvailable(_))), "exit 4 on control");
    fake.clear("control-exit4");
    fake.set("control-old", "");
    assert!(matches!(fake.cli().control(), Err(ControlError::NotAvailable(_))), "an older nika's usage error names the unknown subcommand");
    fake.set("seen-exit4", "");
    assert!(matches!(fake.cli().stop_seen("run_a"), Err(ControlError::NotAvailable(_))), "exit 4 on stop-seen");
}

#[test]
fn a_refused_connection_and_a_question_with_no_answer_in_five_seconds_are_failed_not_not_available() {
    let fake = Fake::new();
    fake.set("control-refused", "");
    assert!(matches!(fake.cli().control(), Err(ControlError::Failed(_))), "a refused connection");
    fake.set("seen-refused", "");
    assert!(matches!(fake.cli().stop_seen("run_a"), Err(ControlError::Failed(_))), "a refused stop-seen");
    fake.clear("control-refused");
    fake.set("control-hang", "");
    let started = Instant::now();
    let answer = fake.cli().control();
    let took = started.elapsed();
    assert!(matches!(&answer, Err(ControlError::Failed(fault)) if fault.kind == FaultKind::Timeout), "{answer:?}");
    assert!(took >= CONTROL_LIMIT && took < Duration::from_secs(9), "its own short limit, not the command's long one: {took:?}");
}

// ----------------------------------------------------------------------- items 11 and 12

#[test]
fn the_end_of_a_run_that_cannot_be_seen_is_sent_once_from_the_event_after_the_last_confirmed_and_run_show_is_never_asked() {
    let fake = Fake::new();
    let link = fake.link();
    report(&link, &[started(), text(2)]);
    link.flush();
    assert_eq!(fake.stored_seqs(), [1, 2], "the server confirmed the first two");

    // The stop comes without names: from here the server answers "run not found" to everything
    // but the event that ends the run.
    fake.set("unseen-run", "");
    link.run_unseen(&RunId::from("run_t"));
    report(&link, &[text(3), text(4)]);
    link.flush();
    assert_eq!(fake.appended_batches(), [vec![1, 2]], "nothing is sent while the end is not queued, and nothing is tried and refused");
    report(&link, &[finished(5)]);
    link.flush();
    assert_eq!(fake.appended_batches(), [vec![1, 2], vec![3, 4, 5]], "one batch, from the event after the last confirmed through the end");
    assert_eq!(fake.stored_seqs(), [1, 2, 3, 4, 5]);
    assert!(fake.run_calls("show").is_empty(), "the server is never asked what it holds for such a run: {:?}", fake.run_calls("show"));
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(fake.run_calls("append").len(), 2, "and it is never sent again");
}

#[test]
fn an_answer_of_run_not_found_to_the_ending_batch_ends_the_upload_is_noted_once_and_is_not_retried() {
    let fake = Fake::new();
    let link = fake.link();
    report(&link, &[started(), text(2)]);
    link.flush();
    fake.set("unseen-run", "");
    fake.set("ended", ""); // the run is ended or gone there: even its end is refused
    link.run_unseen(&RunId::from("run_t"));
    report(&link, &[text(3), finished(4)]);
    link.flush();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fake.appended_batches(), [vec![1, 2], vec![3, 4]], "tried once");
    assert!(fake.run_calls("show").is_empty());
    let notes: Vec<String> = link.warnings().into_iter().filter(|w| w.contains("not found")).collect();
    assert_eq!(notes.len(), 1, "noted once: {:?}", link.warnings());
}

#[test]
fn a_stretch_over_the_batch_limit_is_not_sent_and_one_note_says_how_many_events_were_left() {
    let fake = Fake::new();
    fake.set("append-down", "");
    let link = fake.link();
    let mut events = vec![started()];
    events.extend((2..=600).map(text));
    events.push(finished(601));
    report(&link, &events);
    std::thread::sleep(Duration::from_millis(100));
    link.run_unseen(&RunId::from("run_t"));
    link.flush();
    fake.clear("append-down");
    std::thread::sleep(Duration::from_millis(200));
    assert!(fake.stored_seqs().is_empty(), "nothing was sent: {:?}", fake.stored_seqs().len());
    let notes: Vec<String> = link.warnings().into_iter().filter(|w| w.contains("left unsent")).collect();
    assert_eq!(notes.len(), 1, "one note: {:?}", link.warnings());
    assert!(notes[0].contains("601 events"), "{}", notes[0]);
}

#[test]
fn until_the_stop_arrives_events_refused_with_run_not_found_stay_queued_and_none_is_dropped() {
    let fake = Fake::new();
    fake.set("notfound", "");
    let link = fake.link();
    report(&link, &[started(), text(2), text(3)]);
    link.flush();
    assert!(fake.stored_seqs().is_empty());
    assert!(!fake.run_calls("append").is_empty(), "it tried");
    fake.clear("notfound");
    wait_until("the queued events went up once the server took them", || fake.stored_seqs() == [1, 2, 3]);
}

// ------------------------------------------------- round 2, item 6: a link that joins part-way

#[test]
fn a_link_that_joins_a_run_part_way_asks_what_nika_holds_and_sends_the_events_it_never_confirmed() {
    // The dead process had written 4 events and Nanika got 2 of them. The link of the new process is
    // given the whole log; it must not assume Nanika holds it.
    let fake = Fake::new();
    fake.holds(2);
    let link = fake.link();
    link.catch_up(&log_of(4));
    report(&link, &[text(5), finished(6)]);
    link.flush();
    assert_eq!(fake.stored_seqs(), [1, 2, 3, 4, 5, 6], "{:?}", fake.appended_batches());
    assert!(!fake.run_calls("show").is_empty(), "it asked what Nanika holds");
    let first_sent: Vec<u64> = fake.appended_batches().iter().filter_map(|b| b.first().copied()).collect();
    assert_eq!(first_sent.first(), Some(&3), "from the first event Nanika lacks, not from the log's last: {:?}", fake.appended_batches());
    assert!(fake.run_calls("create").is_empty(), "the run is on the server already");
}

#[test]
fn a_log_that_already_ends_and_was_never_sent_is_sent_to_its_end_by_the_start_up_path() {
    // The process died between writing the run's end and sending it; the next start reads the log
    // (which ends) and only needs the link to carry it to Nanika.
    let fake = Fake::new();
    fake.holds(2);
    let link = fake.link();
    let mut history = log_of(3);
    history.push(finished(4));
    link.catch_up(&history);
    link.flush();
    assert_eq!(fake.stored_seqs(), [1, 2, 3, 4], "{:?}", fake.appended_batches());
}

#[test]
fn a_run_its_agent_can_no_longer_see_sends_its_one_batch_from_the_first_event_of_the_log_and_nika_skips_what_it_holds() {
    let fake = Fake::new();
    fake.holds(2);
    fake.set("unseen-run", "");
    let link = fake.link();
    link.catch_up(&log_of(4));
    link.run_unseen(&RunId::from("run_t"));
    report(&link, &[finished(5)]);
    link.flush();
    assert_eq!(fake.appended_batches(), [vec![1, 2, 3, 4, 5]], "one batch from the first event; nothing can be asked for such a run");
    assert_eq!(fake.stored_seqs(), [1, 2, 3, 4, 5], "Nanika skipped the two it held");
    assert!(fake.run_calls("show").is_empty());
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());
}

#[test]
fn a_log_too_long_for_one_batch_is_not_sent_for_a_run_its_agent_cannot_see_and_one_note_says_so() {
    let fake = Fake::new();
    fake.set("unseen-run", "");
    let link = fake.link();
    let mut history = log_of(600);
    history.push(finished(601));
    link.catch_up(&history);
    link.run_unseen(&RunId::from("run_t"));
    link.flush();
    assert!(fake.appended_batches().is_empty(), "nothing was sent: {:?}", fake.appended_batches().len());
    let notes: Vec<String> = link.warnings().into_iter().filter(|w| w.contains("left unsent")).collect();
    assert_eq!(notes.len(), 1, "{:?}", link.warnings());
    assert!(notes[0].contains("601 events"), "{}", notes[0]);
}

// ----------------------------------------------------- round 2, item 3: a withdraw has a short limit

#[test]
fn a_withdraw_that_does_not_answer_is_given_up_after_the_short_limit_and_the_ended_wait_does_not_hold_the_stop_up() {
    let fake = Fake::new();
    fake.set("withdraw-hang", "");
    let cli = fake.cli(); // its command limit is 30 seconds
    let question = Question {
        title: nk_core::env::clean("Over budget"),
        detail: Clean::empty(),
        options: vec![nk_core::env::clean("go on"), nk_core::env::clean("stop")],
        allow_text: false,
        channel: None,
        thread: None,
    };
    let cancel = CancelToken::new();
    let started = Instant::now();
    let answer = std::thread::scope(|scope| {
        scope.spawn(|| {
            // Once the waiting program has started and said its question's id, the stop comes.
            wait_until("the question was never asked", || fake.calls().iter().any(|c| c.first().map(String::as_str) == Some("ask")));
            std::thread::sleep(Duration::from_millis(400));
            cancel.cancel();
        });
        cli.ask(&question, &cancel)
    });
    assert!(answer.is_err());
    assert!(fake.calls().iter().any(|c| c.first().map(String::as_str) == Some("approvals")), "the withdraw was tried: {:?}", fake.calls());
    assert!(started.elapsed() < Duration::from_secs(9), "the withdraw was given the short limit, not 30 seconds: {:?}", started.elapsed());
}

// ------------------------------------------- round 3: a run Nanika never heard of is made first

#[test]
fn a_run_joined_part_way_that_nika_never_heard_of_is_made_once_from_its_logged_start_and_its_history_is_sent_whole() {
    // The first process died before its `run create` got through (Nanika was down): the log has the
    // run's start and some events, and Nanika answers "run not found" to the first `run show`.
    let fake = Fake::new();
    fake.set("fresh", "");
    let link = fake.link();
    link.catch_up(&log_of(4));
    report(&link, &[text(5), finished(6)]);
    link.flush();
    assert_eq!(fake.stored_seqs(), [1, 2, 3, 4, 5, 6], "the whole history, from the first event: {:?}", fake.appended_batches());
    assert_eq!(fake.run_calls("create").len(), 1, "made once: {:?}", fake.calls());
    let create = &fake.run_calls("create")[0];
    assert!(create.iter().any(|a| a == "run_t") && create.iter().any(|a| a == "T"), "from the logged start (its id and title): {create:?}");
    let verbs: Vec<String> = fake.calls().iter().filter(|c| c.first().map(String::as_str) == Some("run")).filter_map(|c| c.get(1).cloned()).collect();
    assert_eq!(&verbs[..3], ["show", "create", "append"], "asked, then made, then sent: {verbs:?}");
    assert_eq!(fake.appended_batches().first().and_then(|b| b.first()), Some(&1), "{:?}", fake.appended_batches());
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());
}

#[test]
fn a_create_that_is_refused_because_the_run_exists_is_tried_once_and_the_events_stay_queued() {
    // Nanika answers "run not found" to `run show` because this agent cannot see the run, and refuses a
    // second `run create` because the run exists: nothing changes from before, the events wait.
    let fake = Fake::new();
    fake.set("fresh", "");
    fake.set("create-refused", "");
    let link = fake.link();
    link.catch_up(&log_of(4));
    link.flush();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fake.run_calls("create").len(), 1, "tried once, not again at every retry: {:?}", fake.calls());
    assert!(fake.run_calls("append").is_empty(), "no events were sent to a run that could not be made: {:?}", fake.appended_batches());
    assert!(fake.stored_seqs().is_empty());

    // The run becomes visible to this agent (Nanika holds two events of it): the queued events go up.
    fake.clear("fresh");
    fake.holds(2);
    wait_until("the events that stayed queued went up once Nanika answered", || fake.stored_seqs() == [1, 2, 3, 4]);
    assert_eq!(fake.run_calls("create").len(), 1, "and it was never tried again");
}
