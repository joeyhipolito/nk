//! Uploading a run's events, tested against a fake `nika` script that behaves like a small
//! server: it keeps the events it was given in `server.jsonl`, skips ones it holds, refuses
//! a gap the way the real one does, and can be made to fail in the ways a real one can.
//!
//! Where a test needs several events to go up in one append, it first switches the server
//! `down` while it reports them, so they pile up, and brings it back after setting up the
//! failure it wants to see. That keeps the tests from depending on how fast the background
//! thread is.

use super::*;
use nk_core::{AttemptResult, MissionSpec, PhaseId, PhaseKind, PhaseOutcome, RunOutcome, Usage, WorkerExit};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;
use tempfile::TempDir;

/// Flags are files in the script's folder: `old` (no `run` commands), `down` (every run
/// command fails), `append-down` (only `run append` fails), `conflict` (create is refused),
/// `drop-after` (an append stores that many events and then fails), `lose-reply` (an append
/// stores everything and then fails).
const SCRIPT: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; } >> "$dir/calls.log"
srv="$dir/server.jsonl"
held() { if [ -f "$srv" ]; then wc -l < "$srv" | tr -d ' '; else echo 0; fi; }
case "$1" in
  send) echo '{"id":"msg_new"}' ;;
  ask) echo apr_1 >&2; cat "$dir/ask-reply" ;;
  run)
    if [ -f "$dir/old" ]; then echo 'crew: unknown command "run"; run `nika help`' >&2; exit 1; fi
    if [ -f "$dir/down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
    case "$2" in
      create)
        if [ -f "$dir/conflict" ]; then echo 'crew: conflict: this run id belongs to another agent' >&2; exit 1; fi
        echo '{"id":"run_t","state":"running"}' ;;
      show) echo "{\"event_count\":$(held),\"state\":\"running\"}" ;;
      append)
        if [ -f "$dir/append-down" ]; then echo 'crew: cannot reach the server' >&2; exit 1; fi
        in="$dir/append.in"; cat > "$in"
        new="$dir/append.new"; : > "$new"
        h=$(held); stored=0; skipped=0; fail=""
        limit=""; if [ -f "$dir/drop-after" ]; then limit=$(cat "$dir/drop-after"); fi
        echo BATCH >> "$dir/appended.log"; cat "$in" >> "$dir/appended.log"
        while IFS= read -r line; do
          seq=$(printf '%s' "$line" | sed -n 's/^{"seq":\([0-9]*\),.*/\1/p')
          if [ -z "$seq" ]; then seq=$(printf '%s' "$line" | sed -n 's/.*"seq":\([0-9]*\).*/\1/p'); fi
          if [ "$seq" -le "$h" ]; then skipped=$((skipped+1))
          elif [ "$seq" -eq $((h+1)) ]; then
            if [ -n "$limit" ] && [ "$stored" -ge "$limit" ]; then fail=outage; break; fi
            printf '%s\n' "$line" >> "$new"; h=$((h+1)); stored=$((stored+1))
          else
            echo "crew: conflict: gap: the run holds events up to $h, send again from $((h+1))" >&2; exit 1
          fi
        done < "$in"
        cat "$new" >> "$srv"
        if [ -z "$fail" ] && [ -f "$dir/lose-reply" ]; then fail=lost; fi
        if [ -n "$fail" ]; then rm -f "$dir/drop-after" "$dir/lose-reply"; echo 'crew: cannot reach the server' >&2; exit 1; fi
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

    fn config(&self) -> NikaConfig {
        let mut config = NikaConfig::new(self.dir.path().join("crew"), "#runs");
        config.upload_pause = Duration::from_millis(10);
        config.upload_tries = 3;
        config
    }

    fn link(&self) -> NikaLink {
        NikaLink::new(self.config()).unwrap_or_else(|e| panic!("{e}"))
    }

    fn set(&self, flag: &str, contents: &str) {
        std::fs::write(self.dir.path().join(flag), contents).unwrap_or_else(|e| panic!("{e}"));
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

    /// The calls whose first two words are `run <what>`.
    fn run_calls(&self, what: &str) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some("run") && c.get(1).map(String::as_str) == Some(what)).collect()
    }

    /// The events the fake server holds, as JSON.
    fn stored(&self) -> Vec<Value> {
        let raw = std::fs::read_to_string(self.dir.path().join("server.jsonl")).unwrap_or_default();
        raw.lines().map(|l| serde_json::from_str(l).unwrap_or(Value::Null)).collect()
    }

    fn stored_seqs(&self) -> Vec<u64> {
        self.stored().iter().map(|v| v["seq"].as_u64().unwrap_or(0)).collect()
    }

    /// The `seq` of each event in each `run append` the fake saw.
    fn appended_batches(&self) -> Vec<Vec<u64>> {
        let raw = std::fs::read_to_string(self.dir.path().join("appended.log")).unwrap_or_default();
        raw.split("BATCH\n")
            .filter(|b| !b.is_empty())
            .map(|b| b.lines().map(|l| serde_json::from_str::<Value>(l).ok().and_then(|v| v["seq"].as_u64()).unwrap_or(0)).collect())
            .collect()
    }

    /// The text of every message posted with `nika send`.
    fn sent_texts(&self) -> Vec<String> {
        self.calls().into_iter().filter(|c| c.first().map(String::as_str) == Some("send")).map(|c| c[2].clone()).collect()
    }

    fn sends(&self) -> usize {
        self.sent_texts().len()
    }
}

fn run_id() -> RunId {
    RunId::from("run_t")
}

fn ev(seq: u64, phase: Option<&str>, kind: EventKind) -> Event {
    Event { seq, at_ms: 1_000 * seq, run: run_id(), phase: phase.map(PhaseId::from), attempt: None, kind }
}

fn started() -> Event {
    let spec = MissionSpec { title: "T".into(), repo: None, base: None, allow_unchecked: true, phases: vec![] };
    ev(1, None, EventKind::RunStarted { title: "T".into(), repo: None, phases: vec!["build".into()], spec, effort_recorded: false })
}

fn finished(seq: u64) -> Event {
    ev(seq, None, EventKind::RunFinished { outcome: RunOutcome::Accepted })
}

fn text(seq: u64, words: &str) -> Event {
    ev(seq, Some("build"), EventKind::WorkerText { text: words.into() })
}

/// A realistic run: every kind of event the engine emits for one passing phase.
fn whole_run() -> Vec<Event> {
    let usage = Usage { cost_usd: Some(0.25), ..Usage::default() };
    let result = AttemptResult { exit: WorkerExit::Completed, usage, session: None, final_text: "done".into() };
    vec![
        started(),
        ev(2, Some("build"), EventKind::PhaseStarted { kind: PhaseKind::Work }),
        text(3, "thinking"),
        ev(4, Some("build"), EventKind::ToolCall { call_id: "c".into(), tool: "Bash".into(), summary: "ls".into() }),
        ev(5, Some("build"), EventKind::ToolResult { call_id: "c".into(), ok: true, summary: "ok".into() }),
        ev(6, Some("build"), EventKind::AttemptFinished { result }),
        ev(7, Some("build"), EventKind::PhaseFinished { outcome: PhaseOutcome::Passed }),
        finished(8),
    ]
}

fn report(link: &NikaLink, events: &[Event]) {
    for event in events {
        link.on_event(event);
    }
}

/// Lets the background thread make a few failed tries against a server that is down.
fn let_it_fail() {
    std::thread::sleep(Duration::from_millis(100));
}

#[test]
fn the_run_is_created_with_its_id_title_and_place_then_every_event_is_appended_in_order() {
    let fake = Fake::new();
    let link = fake.link();
    let events = whole_run();
    report(&link, &events);
    link.flush();

    let creates = fake.run_calls("create");
    assert_eq!(creates.len(), 1, "{creates:?}");
    assert_eq!(
        creates[0],
        ["run", "create", "--id", "run_t", "--title", "T", "--started-at", "1000", "--channel", "#runs", "--thread", "msg_new"],
        "the run's own thread is its place"
    );
    let want: Vec<Value> = events.iter().map(|e| serde_json::to_value(e).unwrap_or(Value::Null)).collect();
    assert_eq!(fake.stored(), want, "every event, chatter included, equal to what the log holds, in order");
    assert_eq!(link.warnings(), Vec::<String>::new());
    assert_eq!(link.last_error(), None);
}

#[test]
fn a_run_for_a_task_in_an_existing_thread_names_the_task_and_that_thread() {
    let fake = Fake::new();
    let link = NikaLink::new(fake.config().for_task("task_1").in_thread("msg_task")).unwrap_or_else(|e| panic!("{e}"));
    report(&link, &whole_run());
    link.flush();
    assert_eq!(
        fake.run_calls("create")[0],
        ["run", "create", "--id", "run_t", "--title", "T", "--started-at", "1000", "--task", "task_1", "--channel", "#runs", "--thread", "msg_task"]
    );
}

#[test]
fn a_caller_that_says_the_end_itself_gets_no_end_message_but_the_end_is_still_uploaded() {
    let fake = Fake::new();
    let link = NikaLink::new(fake.config().in_thread("msg_task").without_end_announcement()).unwrap_or_else(|e| panic!("{e}"));
    report(&link, &whole_run());
    link.flush();

    let texts = fake.sent_texts();
    assert!(texts.iter().any(|t| t.starts_with("Run started")), "the rest is still reported: {texts:?}");
    assert!(!texts.iter().any(|t| t.starts_with("Run accepted")), "no end message: {texts:?}");
    assert!(
        !fake.calls().iter().any(|c| c.first().map(String::as_str) == Some("state") && c.get(1).map(String::as_str) == Some("done")),
        "no final agent state: {:?}",
        fake.calls()
    );
    assert_eq!(fake.stored_seqs(), (1..=8).collect::<Vec<u64>>(), "the run_finished event is on the server, so it knows how the run ended");
    assert_eq!(fake.stored()[7]["type"], "run_finished");
}

#[test]
fn an_outage_before_the_server_answers_loses_nothing() {
    let fake = Fake::new();
    fake.set("down", "");
    let link = fake.link();
    let events = whole_run();
    report(&link, &events[..3]);
    let_it_fail();
    fake.clear("down");
    report(&link, &events[3..]);
    link.flush();
    assert_eq!(fake.stored_seqs(), (1..=8).collect::<Vec<u64>>());
    assert!(link.warnings().is_empty(), "{:?}", link.warnings());
}

#[test]
fn an_outage_in_the_middle_of_a_batch_is_resumed_from_what_the_server_holds() {
    let fake = Fake::new();
    fake.set("down", "");
    let link = fake.link();
    report(&link, &whole_run());
    let_it_fail();
    fake.set("drop-after", "2"); // the next append stores two events and then fails
    fake.clear("down");
    link.flush();

    assert_eq!(fake.stored_seqs(), (1..=8).collect::<Vec<u64>>(), "nothing lost, doubled or reordered");
    let batches = fake.appended_batches();
    assert!(batches.len() >= 2, "{batches:?}");
    assert_eq!(batches[0], (1..=8).collect::<Vec<u64>>(), "everything waiting went in one append");
    assert_eq!(batches[1], (3..=8).collect::<Vec<u64>>(), "the retry starts where the server left off");
}

#[test]
fn a_server_that_holds_fewer_events_than_expected_is_caught_up() {
    let fake = Fake::new();
    let link = fake.link();
    let events = whole_run();
    report(&link, &events[..3]);
    link.flush();
    assert_eq!(fake.stored_seqs(), vec![1, 2, 3]);

    // The server loses events 2 and 3.
    let before = std::fs::read_to_string(fake.dir.path().join("server.jsonl")).unwrap_or_default();
    let first_line = before.lines().next().unwrap_or("");
    fake.set("server.jsonl", &format!("{first_line}\n"));

    report(&link, &events[3..5]);
    link.flush();
    assert_eq!(fake.stored_seqs(), vec![1, 2, 3, 4, 5], "events 2 and 3 are sent again, then 4 and 5");
}

#[test]
fn a_server_that_already_holds_more_than_expected_is_not_sent_them_again() {
    let fake = Fake::new();
    fake.set("down", "");
    let link = fake.link();
    report(&link, &whole_run()[..4]);
    let_it_fail();
    fake.set("lose-reply", ""); // the next append is stored in full but its reply never arrives
    fake.clear("down");
    link.flush();

    assert_eq!(fake.stored_seqs(), vec![1, 2, 3, 4]);
    let batches = fake.appended_batches();
    assert_eq!(batches, vec![vec![1, 2, 3, 4]], "the server's own count said everything was there, so nothing was sent twice");
}

#[test]
fn events_the_server_already_has_from_an_earlier_process_are_skipped_not_overwritten() {
    let fake = Fake::new();
    fake.set("server.jsonl", "{\"seq\":1,\"earlier\":true}\n{\"seq\":2,\"earlier\":true}\n");
    let link = fake.link();
    report(&link, &whole_run()[..4]);
    link.flush();
    let stored = fake.stored();
    assert_eq!(stored.len(), 4);
    assert_eq!(stored[0]["earlier"], true);
    assert_eq!(stored[1]["earlier"], true);
    assert_eq!(stored[3]["seq"], 4);
}

#[test]
fn an_oversized_event_is_cut_before_it_is_sent_and_the_local_event_is_unchanged() {
    let fake = Fake::new();
    let link = fake.link();
    let big = text(2, &"word ".repeat(80_000));
    let before = big.clone();
    report(&link, &[started(), big.clone(), finished(3)]);
    link.flush();

    let raw = std::fs::read_to_string(fake.dir.path().join("server.jsonl")).unwrap_or_default();
    let longest = raw.lines().map(str::len).max().unwrap_or(0);
    assert!(longest <= 131_072, "{longest} bytes is over the server's limit");
    let stored = fake.stored();
    assert_eq!(stored.len(), 3);
    let cut = stored[1]["text"].as_str().unwrap_or("");
    assert!(cut.starts_with("word word"), "the start is kept");
    assert!(cut.contains("[cut "), "the cut is marked");
    assert_eq!(big, before, "the event the log holds is not touched");
}

#[test]
fn an_old_nika_program_turns_uploading_off_with_one_warning_and_posts_still_work() {
    let fake = Fake::new();
    fake.set("old", "");
    let link = fake.link();
    report(&link, &whole_run());
    link.flush();

    assert_eq!(fake.run_calls("create").len(), 1, "one try, then it is off");
    assert!(fake.run_calls("append").is_empty());
    let warnings = link.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("too old"), "{warnings:?}");
    assert!(fake.sends() >= 2, "the thread messages are unaffected");
    assert_eq!(link.last_error(), None, "an old program is not an error of the run");
}

#[test]
fn a_missing_nika_program_turns_uploading_off_without_waiting_around() {
    let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
    let mut config = NikaConfig::new(dir.path().join("no-such-crew"), "#runs");
    config.upload_pause = Duration::from_secs(30);
    let link = NikaLink::new(config).unwrap_or_else(|e| panic!("{e}"));
    let began = Instant::now();
    report(&link, &whole_run());
    link.flush();
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    let warnings = link.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("cannot start"), "{warnings:?}");
}

#[test]
fn a_run_id_that_belongs_to_another_agent_turns_uploading_off() {
    let fake = Fake::new();
    fake.set("conflict", "");
    let link = fake.link();
    report(&link, &whole_run());
    link.flush();
    assert_eq!(fake.run_calls("create").len(), 1);
    assert!(fake.run_calls("append").is_empty());
    assert!(link.warnings().iter().any(|w| w.contains("belongs to someone else")), "{:?}", link.warnings());
}

#[test]
fn with_uploading_off_no_run_command_is_made() {
    let fake = Fake::new();
    let link = NikaLink::new(fake.config().without_upload()).unwrap_or_else(|e| panic!("{e}"));
    report(&link, &whole_run());
    link.flush();
    assert!(fake.calls().iter().all(|c| c[0] != "run"), "{:?}", fake.calls());
    assert!(fake.sends() >= 2);
    assert!(link.warnings().is_empty());
}

#[test]
fn events_that_arrive_out_of_order_are_still_sent_in_order() {
    let fake = Fake::new();
    let link = fake.link();
    let events = whole_run();
    link.on_event(&events[0]);
    link.on_event(&events[2]);
    link.on_event(&events[1]);
    link.on_event(&events[3]);
    link.flush();
    assert_eq!(fake.stored_seqs(), vec![1, 2, 3, 4]);
    assert_eq!(link.last_error(), None, "no append was ever sent with a hole in it");
}

#[test]
fn a_link_that_joins_a_run_part_way_makes_no_run_and_sends_from_where_it_joined() {
    let fake = Fake::new();
    fake.set("server.jsonl", "{\"seq\":1}\n{\"seq\":2}\n{\"seq\":3}\n");
    let link = fake.link();
    let events = whole_run();
    report(&link, &events[3..5]);
    link.flush();
    assert!(fake.run_calls("create").is_empty(), "the run was made by the process that started it");
    assert_eq!(fake.stored_seqs(), vec![1, 2, 3, 4, 5]);
}

#[test]
fn flush_gives_up_after_its_tries_names_what_was_not_sent_and_can_be_tried_again() {
    let fake = Fake::new();
    fake.set("down", "");
    let link = fake.link();
    report(&link, &whole_run()[..3]);
    let began = Instant::now();
    link.flush();
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    let warnings = link.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("uploaded 0 of 3 events of run_t"), "{warnings:?}");
    assert!(
        warnings[0].contains("nika run create --id run_t --title \"T\" --channel #runs") && warnings[0].contains("nika run append run_t"),
        "the run was never made, so the advice makes it first and then appends: {warnings:?}"
    );
    assert!(link.last_error().is_some_and(|e| e.contains("cannot reach the server")));

    fake.clear("down");
    link.flush();
    assert_eq!(fake.stored_seqs(), vec![1, 2, 3], "the events were kept, so a later flush sends them");
}

#[test]
fn when_the_run_was_made_the_advice_is_only_to_append_the_rest() {
    let fake = Fake::new();
    fake.set("append-down", ""); // the run is created, but no events get through
    let link = fake.link();
    report(&link, &whole_run()[..3]);
    link.flush();
    let warnings = link.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("uploaded 0 of 3 events of run_t"), "{warnings:?}");
    assert!(warnings[0].contains("nika run append run_t") && !warnings[0].contains("nika run create"), "{warnings:?}");
    assert_eq!(fake.run_calls("create").len(), 1, "the run was made once and not again on each try");
}

#[test]
fn the_flush_at_the_end_does_not_wait_out_a_long_pause() {
    let fake = Fake::new();
    fake.set("down", "");
    let mut config = fake.config();
    config.upload_pause = Duration::from_secs(60);
    let link = NikaLink::new(config).unwrap_or_else(|e| panic!("{e}"));
    let events = whole_run();
    report(&link, &events[..2]);
    let_it_fail(); // the first try has failed; the next is 60 s away
    fake.clear("down");
    report(&link, &events[2..]);
    let began = Instant::now();
    link.flush();
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    assert_eq!(fake.stored_seqs(), (1..=8).collect::<Vec<u64>>());
}

#[test]
fn a_question_does_not_wait_for_an_upload_that_is_sitting_out_an_outage() {
    let fake = Fake::new();
    fake.set("down", "");
    fake.set("ask-reply", r#"{"id":"apr_1","status":"answered","answer":"stop","answered_by":"mem_joan"}"#);
    let mut config = fake.config();
    config.upload_pause = Duration::from_secs(60);
    let link = NikaLink::new(config).unwrap_or_else(|e| panic!("{e}"));
    report(&link, &[started()]);
    let_it_fail();
    let ask = HumanAsk { ask_id: "a1".into(), title: "Out of attempts".into(), detail: String::new(), options: vec!["try again".into(), "stop".into()] };
    let began = Instant::now();
    let answer = link.ask(&run_id(), &ask, &CancelToken::new()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(answer.answer, "stop");
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    fake.clear("down"); // so that dropping the link does not wait out the outage
}
