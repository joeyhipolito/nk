//! Turning a program's output stream into events. Pure: no processes, no I/O.
//!
//! Two stream shapes are understood:
//!
//! * Claude Code, `claude -p --output-format stream-json --verbose`: one JSON object per
//!   line with `type` of `system` (the `init` line carries `session_id` and `model`),
//!   `assistant` and `user` (message content blocks of `text`, `tool_use`, `tool_result`)
//!   and a final `result` (`subtype`, `is_error`, `result`, `session_id`,
//!   `total_cost_usd`, `usage`).
//! * Codex, `codex exec --json`: `thread.started` (`thread_id`), `item.started` and
//!   `item.completed` (an `item` of type `agent_message`, `command_execution`,
//!   `file_change`, `mcp_tool_call`, `web_search`, `reasoning`, `error`),
//!   `turn.completed` (`usage`), `turn.failed` and `error`.
//!
//! Unknown lines of valid JSON are ignored so a newer program version does not break a run.
//! A line that is not JSON becomes a `Note` and is skipped.
//!
//! A stream can be given a **cleaner** ([`Stream::cleaned_by`], the log's redactor in practice). It
//! is applied to every piece of the program's free text (what it said, a tool's command or path, a
//! tool's error, the reason a run failed, a line that is not JSON) **before** that text is cut to the
//! length an event keeps, so a long value cannot survive as a piece of what was kept.

use nk_core::{EventKind, Level, Runtime, Usage};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

/// Longest `WorkerText` event, in characters. The start of a long message is kept.
pub(crate) const TEXT_LIMIT: usize = 2000;
/// Characters of the worker's last message kept in `AttemptResult::final_text`. When the
/// message is longer, the END is kept, because a reviewer's verdict comes last.
pub(crate) const FINAL_LIMIT: usize = 8000;
/// Longest one-line tool summary, in characters.
const SUMMARY_LIMIT: usize = 200;

/// Cleans a piece of text (replaces what must not reach the log). Given the whole text, before it is cut.
pub(crate) type Cleaner = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// What the stream said about how the run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Finish {
    /// A final success result was seen.
    Success,
    /// A final failure result was seen, with the program's reason.
    Failure(String),
}

/// Everything learned from a stream so far.
pub(crate) struct Stream {
    runtime: Runtime,
    /// The provider's session id, once seen.
    pub(crate) session: Option<String>,
    /// The model the program reported using, if it said.
    pub(crate) model: Option<String>,
    /// The final success or failure, once seen.
    pub(crate) finish: Option<Finish>,
    /// Tokens and cost reported so far. `provider` and `model` are filled by the caller.
    pub(crate) usage: Usage,
    last_text: String,
    result_text: Option<String>,
    /// Codex tool items that already produced a `ToolCall`.
    announced: HashSet<String>,
    /// Applied to free text before it is cut. Leaves the text as it is unless one was given.
    clean: Cleaner,
}

impl Stream {
    /// An empty stream for a program of this runtime.
    pub(crate) fn new(runtime: Runtime) -> Self {
        Self {
            runtime,
            session: None,
            model: None,
            finish: None,
            usage: Usage::default(),
            last_text: String::new(),
            result_text: None,
            announced: HashSet::new(),
            clean: Arc::new(|text: &str| text.to_string()),
        }
    }

    /// The same stream, cleaning every piece of free text with `clean` before it is cut short.
    pub(crate) fn cleaned_by(mut self, clean: Cleaner) -> Self {
        self.clean = clean;
        self
    }

    /// The worker's last message: the program's final result text when it gave one, else
    /// the last assistant text. When long, the last [`FINAL_LIMIT`] characters with a
    /// leading `…`.
    pub(crate) fn final_text(&self) -> String {
        match &self.result_text {
            Some(text) if !text.trim().is_empty() => cut_tail(text, FINAL_LIMIT),
            _ => self.last_text.clone(),
        }
    }

    /// Reads one output line, updates what is known, and returns the events it implies.
    pub(crate) fn feed(&mut self, line: &str) -> Vec<EventKind> {
        let line = line.trim();
        if line.is_empty() {
            return Vec::new();
        }
        let value = match serde_json::from_str::<Value>(line) {
            Ok(v) if v.is_object() => v,
            _ => return vec![self.malformed(line)],
        };
        match self.runtime {
            Runtime::Claude => self.claude(&value),
            Runtime::Codex => self.codex(&value),
        }
    }

    fn malformed(&self, line: &str) -> EventKind {
        let who = match self.runtime {
            Runtime::Claude => "claude",
            Runtime::Codex => "codex",
        };
        EventKind::Note {
            level: Level::Warn,
            message: format!("skipped a line from {who} that is not a JSON object: {}", cut(&(self.clean)(line), 120)),
        }
    }

    /// Remembers an assistant message as the last one and returns its `WorkerText` event. The
    /// text is cleaned whole before either piece is cut from it.
    fn say(&mut self, text: &str) -> EventKind {
        let text = (self.clean)(text);
        self.last_text = cut_tail(&text, FINAL_LIMIT);
        EventKind::WorkerText { text: cut(&text, TEXT_LIMIT) }
    }

    // ---------------------------------------------------------------- claude

    fn claude(&mut self, v: &Value) -> Vec<EventKind> {
        let clean = Arc::clone(&self.clean);
        let mut out = Vec::new();
        match str_of(v, "type") {
            Some("system") if str_of(v, "subtype") == Some("init") => {
                self.session = str_of(v, "session_id").map(str::to_string).or(self.session.take());
                self.model = str_of(v, "model").map(str::to_string).or(self.model.take());
            }
            Some("assistant") => {
                for block in content_blocks(v) {
                    match str_of(block, "type") {
                        Some("text") => {
                            if let Some(text) = str_of(block, "text").filter(|t| !t.trim().is_empty()) {
                                out.push(self.say(text));
                            }
                        }
                        Some("tool_use") => out.push(EventKind::ToolCall {
                            call_id: str_of(block, "id").unwrap_or_default().to_string(),
                            tool: str_of(block, "name").unwrap_or("tool").to_string(),
                            summary: block.get("input").map(|input| summarize_input(input, clean.as_ref())).unwrap_or_default(),
                        }),
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for block in content_blocks(v) {
                    if str_of(block, "type") == Some("tool_result") {
                        let failed = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                        out.push(EventKind::ToolResult {
                            call_id: str_of(block, "tool_use_id").unwrap_or_default().to_string(),
                            ok: !failed,
                            summary: summarize_output(block.get("content"), failed, clean.as_ref()),
                        });
                    }
                }
            }
            Some("result") => self.claude_result(v),
            _ => {}
        }
        out
    }

    fn claude_result(&mut self, v: &Value) {
        if let Some(id) = str_of(v, "session_id") {
            self.session = Some(id.to_string());
        }
        if let Some(usage) = v.get("usage") {
            self.usage.input_tokens = number(usage, "input_tokens");
            self.usage.output_tokens = number(usage, "output_tokens");
            self.usage.cache_read_tokens = number(usage, "cache_read_input_tokens");
            self.usage.cache_write_tokens = number(usage, "cache_creation_input_tokens");
        }
        self.usage.cost_usd = v.get("total_cost_usd").and_then(Value::as_f64);
        self.result_text = str_of(v, "result").map(|text| (self.clean)(text));
        let subtype = str_of(v, "subtype").unwrap_or("unknown");
        let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
        self.finish = Some(if subtype == "success" && !is_error {
            Finish::Success
        } else {
            let reason = v
                .get("errors")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))
                .filter(|s| !s.is_empty())
                .map(|text| (self.clean)(&text))
                .or_else(|| self.result_text.clone().filter(|s| !s.trim().is_empty()))
                .unwrap_or_default();
            Finish::Failure(cut(format!("claude reported {subtype}: {reason}").trim_end_matches(": "), 500))
        });
    }

    // ----------------------------------------------------------------- codex

    fn codex(&mut self, v: &Value) -> Vec<EventKind> {
        let mut out = Vec::new();
        match str_of(v, "type") {
            Some("thread.started") => {
                if let Some(id) = str_of(v, "thread_id") {
                    self.session = Some(id.to_string());
                }
            }
            Some(kind @ ("item.started" | "item.completed")) => {
                if let Some(item) = v.get("item") {
                    self.codex_item(item, kind == "item.completed", &mut out);
                }
            }
            Some("turn.completed") => {
                if let Some(usage) = v.get("usage") {
                    let cached = number(usage, "cached_input_tokens");
                    // Codex counts cached tokens inside `input_tokens`; Usage keeps them apart.
                    self.usage.input_tokens = number(usage, "input_tokens").saturating_sub(cached);
                    self.usage.cache_read_tokens = cached;
                    self.usage.output_tokens = number(usage, "output_tokens");
                }
                self.finish = Some(Finish::Success);
            }
            Some("turn.failed") => {
                let reason = (self.clean)(v.get("error").and_then(|e| str_of(e, "message")).unwrap_or("no reason given"));
                self.finish = Some(Finish::Failure(cut(&format!("codex turn failed: {reason}"), 500)));
            }
            Some("error") => {
                let message = (self.clean)(str_of(v, "message").unwrap_or("unknown error"));
                out.push(EventKind::Note { level: Level::Warn, message: format!("codex: {}", cut(&message, 300)) });
            }
            _ => {}
        }
        out
    }

    fn codex_item(&mut self, item: &Value, completed: bool, out: &mut Vec<EventKind>) {
        let clean = Arc::clone(&self.clean);
        let id = str_of(item, "id").unwrap_or_default().to_string();
        let kind = str_of(item, "type").unwrap_or_default();
        let (tool, summary) = match kind {
            "agent_message" => {
                if completed && let Some(text) = str_of(item, "text").filter(|t| !t.trim().is_empty()) {
                    out.push(self.say(text));
                }
                return;
            }
            "error" => {
                if completed {
                    let message = clean(str_of(item, "message").unwrap_or("unknown error"));
                    out.push(EventKind::Note { level: Level::Warn, message: format!("codex: {}", cut(&message, 300)) });
                }
                return;
            }
            "command_execution" => ("command".to_string(), cut_line(&clean(str_of(item, "command").unwrap_or_default()))),
            "file_change" => ("file_change".to_string(), summarize_changes(item, clean.as_ref())),
            "mcp_tool_call" => (
                format!("{}.{}", str_of(item, "server").unwrap_or("mcp"), str_of(item, "tool").unwrap_or("tool")),
                String::new(),
            ),
            "web_search" => ("web_search".to_string(), cut_line(&clean(str_of(item, "query").unwrap_or_default()))),
            _ => return, // reasoning, plans and anything newer
        };
        if self.announced.insert(id.clone()) {
            out.push(EventKind::ToolCall { call_id: id.clone(), tool, summary });
        }
        if completed {
            let status = str_of(item, "status").unwrap_or("completed");
            let exit = item.get("exit_code").and_then(Value::as_i64);
            let ok = status == "completed" && exit.unwrap_or(0) == 0;
            let summary = match (kind, exit) {
                ("command_execution", Some(code)) => {
                    let lines = str_of(item, "aggregated_output").map_or(0, |o| o.lines().count());
                    format!("exit {code}, {lines} lines of output")
                }
                _ => status.to_string(),
            };
            out.push(EventKind::ToolResult { call_id: id, ok, summary });
        }
    }
}

// --------------------------------------------------------------------- helpers

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn number(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// The content blocks of a Claude `assistant` or `user` message.
fn content_blocks(v: &Value) -> impl Iterator<Item = &Value> {
    v.get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The first `max` characters of `text`, with `…` after them when something was cut.
/// Cuts on a character boundary.
pub(crate) fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_string(),
        Some((at, _)) => format!("{}…", &text[..at]),
    }
}

/// The last `max` characters of `text`, with `…` before them when something was cut.
/// Cuts on a character boundary.
pub(crate) fn cut_tail(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let start = text.char_indices().nth(total - max).map_or(text.len(), |(at, _)| at);
    format!("…{}", &text[start..])
}

/// The first non-empty line of `text`, cut to the summary length.
fn cut_line(text: &str) -> String {
    cut(text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim(), SUMMARY_LIMIT)
}

/// A one-line description of a tool call's input: the command, the file path, the
/// pattern. Never the content being written. The text is cleaned before its first line is cut.
fn summarize_input(input: &Value, clean: &dyn Fn(&str) -> String) -> String {
    for key in ["command", "file_path", "path", "pattern", "url", "query", "description"] {
        if let Some(text) = str_of(input, key) {
            return cut_line(&clean(text));
        }
    }
    String::new()
}

/// A one-line description of a tool result that never includes the output itself:
/// the first line of an error (cleaned before it is cut), or the size of a success.
fn summarize_output(content: Option<&Value>, failed: bool, clean: &dyn Fn(&str) -> String) -> String {
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            blocks.iter().filter_map(|b| str_of(b, "text")).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    };
    if failed {
        let line = cut_line(&clean(&text));
        return if line.is_empty() { "error".to_string() } else { line };
    }
    match text.lines().count() {
        0 => "ok, no output".to_string(),
        1 => "ok, 1 line".to_string(),
        n => format!("ok, {n} lines"),
    }
}

/// `update src/a.rs, add src/b.rs` for a Codex `file_change` item.
fn summarize_changes(item: &Value, clean: &dyn Fn(&str) -> String) -> String {
    let changes = item.get("changes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let list: Vec<String> = changes
        .iter()
        .map(|c| format!("{} {}", str_of(c, "kind").unwrap_or("change"), str_of(c, "path").unwrap_or("?")))
        .collect();
    cut(&clean(&list.join(", ")), SUMMARY_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(runtime: Runtime, lines: &[&str]) -> (Stream, Vec<EventKind>) {
        let mut stream = Stream::new(runtime);
        let events = lines.iter().flat_map(|l| stream.feed(l)).collect();
        (stream, events)
    }

    /// 9,020 characters: a `HEAD` marker, 4,496 `a`s, 4,500 `é`s, then a verdict line.
    /// Keeping the last 8,000 drops the first 1,020, which includes the marker.
    fn long_message() -> String {
        format!("HEAD{}{}VERDICT: no blockers", "a".repeat(4496), "é".repeat(4500))
    }

    /// Asserts `text` is the end of `long_message()`: `…` then exactly the last 8,000 characters.
    fn assert_is_the_tail(text: &str) {
        let full = long_message();
        let tail: String = full.chars().skip(full.chars().count() - FINAL_LIMIT).collect();
        assert_eq!(text.chars().count(), FINAL_LIMIT + 1);
        assert_eq!(text, format!("…{tail}"));
        assert!(text.ends_with("VERDICT: no blockers"));
        assert!(!text.contains("HEAD"), "the start must be the part that was dropped");
    }

    #[test]
    fn cut_stops_on_a_character_boundary_and_marks_the_cut() {
        assert_eq!(cut("héllo wörld", 5), "héllo…");
        assert_eq!(cut("short", 5), "short");
        assert_eq!(cut("", 5), "");
    }

    #[test]
    fn cut_tail_keeps_the_end_on_a_character_boundary_with_a_leading_ellipsis() {
        assert_eq!(cut_tail("héllo wörld", 5), "…wörld");
        assert_eq!(cut_tail("héllo wörld", 11), "héllo wörld");
        assert_eq!(cut_tail("short", 5), "short");
        assert_eq!(cut_tail("", 5), "");
        assert_eq!(cut_tail("日本語のテキスト", 3), "…キスト");
        assert_eq!(cut_tail("abc", 0), "…");
    }

    #[test]
    fn claude_text_events_keep_the_start_but_final_text_keeps_the_end() {
        let long = long_message();
        let line = format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{long}"}}]}}}}"#);
        let (stream, events) = feed_all(Runtime::Claude, &[&line]);
        match &events[..] {
            [EventKind::WorkerText { text }] => {
                assert_eq!(text.chars().count(), TEXT_LIMIT + 1);
                assert!(text.starts_with("HEAD") && text.ends_with('…'));
            }
            other => panic!("unexpected {other:?}"),
        }
        // No result line: the last assistant message is the final text.
        assert_is_the_tail(&stream.final_text());
    }

    #[test]
    fn claude_final_result_text_keeps_the_end() {
        let line = format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"{}"}}"#,
            long_message()
        );
        let (stream, _) = feed_all(Runtime::Claude, &[&line]);
        assert_is_the_tail(&stream.final_text());
    }

    #[test]
    fn a_short_final_text_is_kept_whole() {
        let (stream, _) = feed_all(
            Runtime::Claude,
            &[r#"{"type":"result","subtype":"success","is_error":false,"result":"all good"}"#],
        );
        assert_eq!(stream.final_text(), "all good");
    }

    #[test]
    fn codex_final_text_keeps_the_end_of_a_long_last_message() {
        let early = format!(r#"{{"type":"item.completed","item":{{"id":"a","type":"agent_message","text":"{}"}}}}"#, "x".repeat(9000));
        let last = format!(r#"{{"type":"item.completed","item":{{"id":"b","type":"agent_message","text":"{}"}}}}"#, long_message());
        let (stream, events) = feed_all(
            Runtime::Codex,
            &[&early, &last, r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#],
        );
        assert_eq!(events.len(), 2);
        assert_is_the_tail(&stream.final_text());
    }

    #[test]
    fn claude_tool_calls_show_the_command_or_path_never_the_contents() {
        let (_, events) = feed_all(
            Runtime::Claude,
            &[
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test\necho hi"}}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Write","input":{"file_path":"src/a.rs","content":"SECRET BODY"}}]}}"#,
            ],
        );
        assert_eq!(
            events,
            vec![
                EventKind::ToolCall { call_id: "t1".into(), tool: "Bash".into(), summary: "cargo test".into() },
                EventKind::ToolCall { call_id: "t2".into(), tool: "Write".into(), summary: "src/a.rs".into() },
            ]
        );
    }

    #[test]
    fn claude_tool_results_report_size_or_the_first_error_line_only() {
        let (_, events) = feed_all(
            Runtime::Claude,
            &[
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"line one\nline two\nline three"}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":[{"type":"text","text":"No such file\nmore detail"}]}]}}"#,
            ],
        );
        assert_eq!(
            events,
            vec![
                EventKind::ToolResult { call_id: "t1".into(), ok: true, summary: "ok, 3 lines".into() },
                EventKind::ToolResult { call_id: "t2".into(), ok: false, summary: "No such file".into() },
            ]
        );
    }

    #[test]
    fn claude_init_and_result_give_session_usage_and_cost() {
        let (stream, _) = feed_all(
            Runtime::Claude,
            &[
                r#"{"type":"system","subtype":"init","session_id":"s-1","model":"claude-sonnet-5-5"}"#,
                r#"{"type":"result","subtype":"success","is_error":false,"result":"all done","session_id":"s-1","total_cost_usd":0.0421,"usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":300,"cache_creation_input_tokens":40}}"#,
            ],
        );
        assert_eq!(stream.session.as_deref(), Some("s-1"));
        assert_eq!(stream.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(stream.finish, Some(Finish::Success));
        assert_eq!(stream.final_text(), "all done");
        assert_eq!(
            (stream.usage.input_tokens, stream.usage.output_tokens, stream.usage.cache_read_tokens, stream.usage.cache_write_tokens),
            (10, 20, 300, 40)
        );
        assert_eq!(stream.usage.cost_usd, Some(0.0421));
    }

    #[test]
    fn claude_result_without_a_cost_leaves_the_cost_empty_not_zero() {
        let (stream, _) = feed_all(
            Runtime::Claude,
            &[r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":1,"output_tokens":2}}"#],
        );
        assert_eq!(stream.usage.cost_usd, None);
    }

    #[test]
    fn claude_error_results_become_failures_with_the_reason() {
        let (stream, _) = feed_all(
            Runtime::Claude,
            &[r#"{"type":"result","subtype":"error_max_turns","is_error":true,"errors":["too many turns"]}"#],
        );
        assert_eq!(stream.finish, Some(Finish::Failure("claude reported error_max_turns: too many turns".into())));
        let (stream, _) = feed_all(Runtime::Claude, &[r#"{"type":"result","subtype":"success","is_error":true,"result":"boom"}"#]);
        assert!(matches!(stream.finish, Some(Finish::Failure(_))));
    }

    #[test]
    fn lines_that_are_not_json_objects_become_notes_and_are_skipped() {
        let (stream, events) = feed_all(Runtime::Claude, &["not json at all", "[1,2]", "", r#"{"type":"mystery"}"#]);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| matches!(e, EventKind::Note { level: Level::Warn, .. })));
        assert_eq!(stream.finish, None);
    }

    #[test]
    fn codex_stream_gives_calls_results_text_session_and_usage() {
        let (stream, events) = feed_all(
            Runtime::Codex,
            &[
                r#"{"type":"thread.started","thread_id":"th-9"}"#,
                r#"{"type":"turn.started"}"#,
                r#"{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"cargo test","status":"in_progress"}}"#,
                r#"{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"cargo test","aggregated_output":"a\nb\n","exit_code":0,"status":"completed"}}"#,
                r#"{"type":"item.completed","item":{"id":"item_1","type":"file_change","changes":[{"path":"src/a.rs","kind":"update"},{"path":"src/b.rs","kind":"add"}],"status":"completed"}}"#,
                r#"{"type":"item.completed","item":{"id":"item_2","type":"reasoning","text":"thinking"}}"#,
                r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"Done."}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":50}}"#,
            ],
        );
        assert_eq!(
            events,
            vec![
                EventKind::ToolCall { call_id: "item_0".into(), tool: "command".into(), summary: "cargo test".into() },
                EventKind::ToolResult { call_id: "item_0".into(), ok: true, summary: "exit 0, 2 lines of output".into() },
                EventKind::ToolCall { call_id: "item_1".into(), tool: "file_change".into(), summary: "update src/a.rs, add src/b.rs".into() },
                EventKind::ToolResult { call_id: "item_1".into(), ok: true, summary: "completed".into() },
                EventKind::WorkerText { text: "Done.".into() },
            ]
        );
        assert_eq!(stream.session.as_deref(), Some("th-9"));
        assert_eq!(stream.finish, Some(Finish::Success));
        assert_eq!(stream.final_text(), "Done.");
        assert_eq!((stream.usage.input_tokens, stream.usage.cache_read_tokens, stream.usage.output_tokens), (600, 400, 50));
        assert_eq!(stream.usage.cost_usd, None);
    }

    #[test]
    fn codex_failed_command_is_a_failed_result_and_turn_failed_is_a_failure() {
        let (stream, events) = feed_all(
            Runtime::Codex,
            &[
                r#"{"type":"item.completed","item":{"id":"i","type":"command_execution","command":"false","aggregated_output":"","exit_code":1,"status":"failed"}}"#,
                r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
                r#"{"type":"turn.failed","error":{"message":"stream closed"}}"#,
            ],
        );
        assert!(matches!(&events[1], EventKind::ToolResult { ok: false, .. }));
        assert!(matches!(&events[2], EventKind::Note { .. }));
        assert_eq!(stream.finish, Some(Finish::Failure("codex turn failed: stream closed".into())));
    }

    // ---------------------------------------------------------------- the cleaner (round 6)

    /// A stream whose cleaner replaces the 60-character value `SECRET60` wherever it stands.
    fn cleaning(runtime: Runtime) -> (Stream, String) {
        let secret = "s3".repeat(30);
        let replaced = secret.clone();
        (Stream::new(runtime).cleaned_by(Arc::new(move |text: &str| text.replace(&replaced, "[x]"))), secret)
    }

    fn shows(events: &[EventKind], piece: &str) -> bool {
        format!("{events:?}").contains(piece)
    }

    #[test]
    fn a_value_is_cleaned_out_of_a_claude_tool_call_text_and_error_before_each_is_cut_short() {
        let (mut stream, secret) = cleaning(Runtime::Claude);
        let command = format!("echo {} {secret}", "A".repeat(150));
        let lines = [
            format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"{command}"}}}}]}}}}"#),
            format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{} {secret}"}}]}}}}"#, "B".repeat(1990)),
            format!(r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"{} {secret}"}}]}}}}"#, "C".repeat(190)),
        ];
        let events: Vec<EventKind> = lines.iter().flat_map(|l| stream.feed(l)).collect();
        assert_eq!(events.len(), 3);
        assert!(!shows(&events, &secret[..10]), "a piece of the value is in {events:?}");
        assert!(shows(&events, "[x]"), "{events:?}");
        // What would have been left of the value had the text been cut first.
        assert!(!stream.final_text().contains(&secret[..10]));
    }

    #[test]
    fn a_value_is_cleaned_out_of_a_failure_reason_the_final_text_and_a_line_that_is_not_json() {
        let (mut stream, secret) = cleaning(Runtime::Claude);
        let events = stream.feed(&format!("not json {secret}"));
        assert!(!shows(&events, &secret[..10]), "{events:?}");
        stream.feed(&format!(r#"{{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["the key {secret} was refused"]}}"#));
        assert_eq!(stream.finish, Some(Finish::Failure("claude reported error_during_execution: the key [x] was refused".into())));
        let (mut stream, secret) = cleaning(Runtime::Claude);
        stream.feed(&format!(r#"{{"type":"result","subtype":"success","is_error":false,"result":"done {secret}"}}"#));
        assert_eq!(stream.final_text(), "done [x]");
    }

    #[test]
    fn a_value_is_cleaned_out_of_what_codex_ran_said_and_failed_with() {
        let (mut stream, secret) = cleaning(Runtime::Codex);
        let lines = [
            format!(r#"{{"type":"item.started","item":{{"id":"i","type":"command_execution","command":"echo {} {secret}","status":"in_progress"}}}}"#, "A".repeat(150)),
            format!(r#"{{"type":"item.completed","item":{{"id":"j","type":"web_search","query":"{} {secret}"}}}}"#, "Q".repeat(190)),
            format!(r#"{{"type":"error","message":"{} {secret}"}}"#, "E".repeat(280)),
            format!(r#"{{"type":"turn.failed","error":{{"message":"the key {secret} was refused"}}}}"#),
        ];
        let events: Vec<EventKind> = lines.iter().flat_map(|l| stream.feed(l)).collect();
        assert!(!shows(&events, &secret[..10]), "{events:?}");
        assert_eq!(stream.finish, Some(Finish::Failure("codex turn failed: the key [x] was refused".into())));
    }
}
