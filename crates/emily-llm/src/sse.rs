//! Protocol-agnostic server-sent-events driver.
//!
//! Turns a byte stream into `(event, data)` pairs (via `eventsource-stream`) and feeds them
//! through a pure [`SseParser`] state machine that yields [`StreamEvent`]s.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::Bytes;
use eventsource_stream::{EventStreamError, Eventsource};
use futures::{Stream, StreamExt};
use serde_json::Value;

use crate::error::LlmError;
use crate::{EventStream, StreamEvent};

/// Longest gap between two chunks before a stream is considered stalled.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// A pure state machine that interprets one provider's SSE events.
pub(crate) trait SseParser: Send + 'static {
    /// Handle one SSE event. `event` is the SSE event name (`"message"` when absent).
    fn on_event(&mut self, event: &str, data: &str) -> Result<Vec<StreamEvent>, LlmError>;
    /// Called when the byte stream ends before the parser reported completion.
    fn on_end(&mut self) -> Result<Vec<StreamEvent>, LlmError>;
    /// True once the terminal event has been produced; the driver then stops reading.
    fn is_finished(&self) -> bool;
}

struct Driver<S, P> {
    events: S,
    parser: P,
    pending: VecDeque<StreamEvent>,
    closed: bool,
    first_event_logged: bool,
}

/// Drive `parser` with the SSE events found in `bytes`.
///
/// Dropping the returned stream drops the underlying byte stream and so aborts the HTTP request.
pub(crate) fn drive<B, E, P>(
    bytes: B,
    parser: P,
    provider: String,
    started: Instant,
    idle: Duration,
) -> EventStream
where
    B: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<LlmError> + Send + 'static,
    P: SseParser,
{
    let state = Driver {
        events: Box::pin(bytes.eventsource()),
        parser,
        pending: VecDeque::new(),
        closed: false,
        first_event_logged: false,
    };
    futures::stream::unfold((state, provider), move |(mut st, provider)| async move {
        loop {
            if let Some(ev) = st.pending.pop_front() {
                if !st.first_event_logged {
                    st.first_event_logged = true;
                    tracing::debug!(
                        provider = %provider,
                        first_event_ms = started.elapsed().as_millis() as u64,
                        "first stream event"
                    );
                }
                if let StreamEvent::Done { stop_reason, usage } = &ev {
                    tracing::debug!(
                        provider = %provider,
                        ?stop_reason,
                        input_tokens = usage.input_tokens,
                        output_tokens = usage.output_tokens,
                        cache_read_tokens = usage.cache_read_tokens,
                        total_ms = started.elapsed().as_millis() as u64,
                        "stream done"
                    );
                }
                return Some((Ok(ev), (st, provider)));
            }
            if st.closed || st.parser.is_finished() {
                return None;
            }
            match tokio::time::timeout(idle, st.events.next()).await {
                Err(_) => {
                    st.closed = true;
                    let err = LlmError::Protocol(format!(
                        "no data from {provider} for {}s",
                        idle.as_secs()
                    ));
                    return Some((Err(err), (st, provider)));
                }
                Ok(None) => {
                    st.closed = true;
                    match st.parser.on_end() {
                        Ok(evs) => st.pending.extend(evs),
                        Err(e) => return Some((Err(e), (st, provider))),
                    }
                }
                Ok(Some(Err(e))) => {
                    st.closed = true;
                    return Some((Err(map_sse_error(e)), (st, provider)));
                }
                Ok(Some(Ok(ev))) => match st.parser.on_event(&ev.event, &ev.data) {
                    Ok(evs) => st.pending.extend(evs),
                    Err(e) => {
                        st.closed = true;
                        return Some((Err(e), (st, provider)));
                    }
                },
            }
        }
    })
    .boxed()
}

fn map_sse_error<E: Into<LlmError>>(e: EventStreamError<E>) -> LlmError {
    match e {
        EventStreamError::Transport(e) => e.into(),
        EventStreamError::Utf8(e) => {
            LlmError::Protocol(format!("invalid UTF-8 in SSE stream: {e}"))
        }
        EventStreamError::Parser(e) => LlmError::Protocol(format!("malformed SSE stream: {e}")),
    }
}

/// Parse a tool-call argument string into a JSON object.
///
/// Empty input yields `{}`. Malformed or non-object input yields
/// `{"__invalid_arguments": "<parser error>", "__truncated": bool}` so the agent can report it
/// to the model instead of running the tool with bogus arguments. `__truncated` is true when the
/// JSON ended prematurely (an output-token cut-off).
pub(crate) fn parse_tool_args(raw: &str, tool: &str) -> Value {
    let invalid = |msg: String, truncated: bool| serde_json::json!({"__invalid_arguments": msg, "__truncated": truncated});
    if raw.trim().is_empty() {
        return Value::Object(serde_json::Map::new());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(mut args)) => {
            // The marker is ours alone: a model cannot ask for a call to be read as cut off.
            args.remove(PARTIAL_KEY);
            Value::Object(args)
        }
        Ok(_) => {
            tracing::warn!(tool, "tool arguments were not a JSON object");
            invalid("tool arguments were not a JSON object".into(), false)
        }
        Err(e) => {
            if e.is_eof()
                && PARTIAL_OK_TOOLS.contains(&tool)
                && let Some(salvaged) = salvage_file_args(raw)
            {
                tracing::warn!(
                    tool,
                    kept_chars = salvaged["content"]
                        .as_str()
                        .map_or(0, |c| c.chars().count()),
                    "tool arguments were cut off; keeping the part that arrived"
                );
                return salvaged;
            }
            tracing::warn!(tool, error = %e, "malformed tool arguments");
            invalid(e.to_string(), e.is_eof())
        }
    }
}

/// Tools for which a cut-off call is still useful, because what arrived is a safe prefix of what
/// was meant: a file written so far can be continued with an append. Every other tool gets the
/// error, since half a command or half an edit must never run.
pub const PARTIAL_OK_TOOLS: &[&str] = &["write_file", "append_file"];

/// The marker key of a call whose `content` was cut off (see [`PARTIAL_OK_TOOLS`]). The tool
/// keeps whole lines only and tells the model how far it got.
pub const PARTIAL_KEY: &str = "__partial";

/// What [`salvage_file_args`] finds in cut-off JSON: the fields that arrived whole, and the
/// string the cut fell inside, with its key.
struct Scanned {
    done: serde_json::Map<String, Value>,
    open: Option<(String, String)>,
}

/// A JSON string that was read: whole, or cut by the end of the input (with what arrived).
enum Str {
    Whole(String, usize),
    Cut(String),
}

/// Read the JSON string at the start of `s` (which begins with `"`). `None`: not valid JSON
/// (more than a cut).
fn read_json_string(s: &str) -> Option<Str> {
    let mut out = String::new();
    let mut chars = s.char_indices().skip(1);
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some(Str::Whole(out, at + 1)),
            '\\' => {
                let Some((_, e)) = chars.next() else {
                    return Some(Str::Cut(out));
                };
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    '/' | '\\' | '"' => out.push(e),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).map(|(_, h)| h).collect();
                        if hex.len() < 4 {
                            return Some(Str::Cut(out));
                        }
                        let unit = u32::from_str_radix(&hex, 16).ok()?;
                        if (0xD800..0xDC00).contains(&unit) {
                            // A high surrogate needs its low half, which may not have arrived.
                            let rest = &s[chars.clone().next().map_or(s.len(), |(i, _)| i)..];
                            let Some(low) = rest.strip_prefix("\\u").and_then(|r| r.get(..4))
                            else {
                                return Some(Str::Cut(out));
                            };
                            let low = u32::from_str_radix(low, 16).ok()?;
                            let ch =
                                char::from_u32(0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00))?;
                            out.push(ch);
                            chars.by_ref().take(6).for_each(drop);
                        } else {
                            out.push(char::from_u32(unit)?);
                        }
                    }
                    _ => return None,
                }
            }
            c => out.push(c),
        }
    }
    Some(Str::Cut(out))
}

/// Read a JSON object that ends early: its whole fields, and the string it ended inside.
fn scan_cut_object(raw: &str) -> Option<Scanned> {
    let mut pos = raw.find('{')? + 1;
    if !raw[..pos - 1].trim().is_empty() {
        return None;
    }
    let mut done = serde_json::Map::new();
    loop {
        let rest = raw[pos..].trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        pos = raw.len() - rest.len();
        if rest.is_empty() || rest.starts_with('}') {
            return Some(Scanned { done, open: None });
        }
        if !rest.starts_with('"') {
            return None;
        }
        let Str::Whole(key, used) = read_json_string(rest)? else {
            // Cut inside a key: nothing more arrived.
            return Some(Scanned { done, open: None });
        };
        pos += used;
        let after = raw[pos..].trim_start();
        let Some(value) = after.strip_prefix(':').map(str::trim_start) else {
            return if after.is_empty() {
                Some(Scanned { done, open: None })
            } else {
                None
            };
        };
        pos = raw.len() - value.len();
        if value.starts_with('"') {
            match read_json_string(value)? {
                Str::Whole(text, used) => {
                    done.insert(key, Value::String(text));
                    pos += used;
                }
                Str::Cut(text) => {
                    return Some(Scanned {
                        done,
                        open: Some((key, text)),
                    });
                }
            }
        } else {
            let mut values = serde_json::Deserializer::from_str(value).into_iter::<Value>();
            match values.next() {
                Some(Ok(v)) => {
                    pos += values.byte_offset();
                    done.insert(key, v);
                }
                // Cut inside a number, array or object: nothing usable follows.
                _ => return Some(Scanned { done, open: None }),
            }
        }
    }
}

/// For [`PARTIAL_OK_TOOLS`]: arguments cut off inside `content`, as `{"path", "content"}` with
/// the text that arrived and `__partial: true`. `None` when the path did not arrive whole or the
/// cut was not inside `content` (then it is the plain truncation error). If `content` had in
/// fact arrived whole and only the closing brace is missing, the call is complete and is
/// returned without the marker.
fn salvage_file_args(raw: &str) -> Option<Value> {
    let Scanned { done, open } = scan_cut_object(raw)?;
    let path = done
        .get("path")?
        .as_str()
        .filter(|p| !p.trim().is_empty())?;
    match open {
        Some((key, text)) if key == "content" => {
            Some(serde_json::json!({"path": path, "content": text, PARTIAL_KEY: true}))
        }
        Some(_) => None,
        None => {
            let content = done.get("content")?.as_str()?;
            Some(serde_json::json!({"path": path, "content": content}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    #[derive(Debug)]
    struct TestErr;
    impl From<TestErr> for LlmError {
        fn from(_: TestErr) -> Self {
            LlmError::Protocol("transport".into())
        }
    }

    /// Echoes every event as a text delta; finishes on `[DONE]`.
    #[derive(Default)]
    struct Echo {
        done: bool,
        ended: bool,
    }
    impl SseParser for Echo {
        fn on_event(&mut self, event: &str, data: &str) -> Result<Vec<StreamEvent>, LlmError> {
            if data == "[DONE]" {
                self.done = true;
                return Ok(vec![]);
            }
            Ok(vec![StreamEvent::TextDelta(format!("{event}:{data}"))])
        }
        fn on_end(&mut self) -> Result<Vec<StreamEvent>, LlmError> {
            self.ended = true;
            Ok(vec![StreamEvent::TextDelta("end".into())])
        }
        fn is_finished(&self) -> bool {
            self.done
        }
    }

    async fn run(chunks: Vec<&'static str>) -> Vec<Result<StreamEvent, LlmError>> {
        let bytes = stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok::<_, TestErr>(Bytes::from_static(c.as_bytes()))),
        );
        let s = drive(
            bytes,
            Echo::default(),
            "t".into(),
            Instant::now(),
            IDLE_TIMEOUT,
        );
        s.collect().await
    }

    fn texts(r: Vec<Result<StreamEvent, LlmError>>) -> Vec<String> {
        r.into_iter()
            .map(|e| match e {
                Ok(StreamEvent::TextDelta(t)) => t,
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn splits_events_across_chunks_and_names_them() {
        let out = texts(
            run(vec![
                "event: a\ndata: 1\n\nda",
                "ta: 2\n\nevent: c\ndata: x\n",
                "data: y\n\n",
            ])
            .await,
        );
        assert_eq!(out, ["a:1", "message:2", "c:x\ny", "end"]);
    }

    #[tokio::test]
    async fn stops_reading_after_done() {
        let out = texts(run(vec!["data: 1\n\ndata: [DONE]\n\ndata: 2\n\n"]).await);
        assert_eq!(out, ["message:1"]);
    }

    #[test]
    fn tool_args_fallbacks() {
        assert_eq!(parse_tool_args("", "t"), serde_json::json!({}));
        assert_eq!(parse_tool_args("  ", "t"), serde_json::json!({}));
        let v = parse_tool_args("{\"a\": \"abc", "t");
        assert!(v["__invalid_arguments"].is_string());
        assert_eq!(v["__truncated"], true);
        let v = parse_tool_args("{\"a\" 1}", "t");
        assert!(v["__invalid_arguments"].is_string());
        assert_eq!(v["__truncated"], false);
        assert_eq!(parse_tool_args("[1]", "t")["__truncated"], false);
        assert_eq!(
            parse_tool_args("{\"a\":1}", "t"),
            serde_json::json!({"a": 1})
        );
    }

    fn salvaged(raw: &str, tool: &str) -> Value {
        parse_tool_args(raw, tool)
    }

    #[test]
    fn a_cut_off_write_keeps_the_text_that_arrived() {
        let v = salvaged(
            r#"{"path": "a/b.py", "content": "line 1\nline \"2\"\nli"#,
            "write_file",
        );
        assert_eq!(v["path"], "a/b.py");
        assert_eq!(v["content"], "line 1\nline \"2\"\nli");
        assert_eq!(v[PARTIAL_KEY], true);
        assert!(v.get("__invalid_arguments").is_none());
        let v = salvaged(r#"{"path":"a.txt","content":"x"#, "append_file");
        assert_eq!(v["content"], "x");
        assert_eq!(v[PARTIAL_KEY], true);
    }

    #[test]
    fn a_cut_inside_an_escape_drops_only_the_half_escape() {
        for (raw, kept) in [
            (r#"{"path":"p","content":"ab\"#, "ab"),
            (r#"{"path":"p","content":"ab\u00"#, "ab"),
            (r#"{"path":"p","content":"ab\u00e9c"#, "abéc"),
            (r#"{"path":"p","content":"ab\ud83d"#, "ab"),
            (r#"{"path":"p","content":"ab\ud83d\ude0"#, "ab"),
            (r#"{"path":"p","content":"ab\ud83d\ude00c"#, "ab😀c"),
        ] {
            let v = salvaged(raw, "write_file");
            assert_eq!(v["content"], kept, "{raw}");
            assert_eq!(v[PARTIAL_KEY], true, "{raw}");
        }
    }

    #[test]
    fn content_that_arrived_whole_is_a_complete_call() {
        let v = salvaged(r#"{"path": "a.txt", "content": "done""#, "write_file");
        assert_eq!(v, serde_json::json!({"path": "a.txt", "content": "done"}));
    }

    #[test]
    fn other_cut_offs_stay_errors() {
        // Not a tool where half a result is safe.
        for tool in ["run_command", "edit_file", "make_pdf", "deep_work"] {
            let v = salvaged(r#"{"path": "a", "content": "abc"#, tool);
            assert_eq!(v["__truncated"], true, "{tool}");
            assert!(v.get(PARTIAL_KEY).is_none(), "{tool}");
        }
        // The path did not arrive whole, or the cut was before the content, or inside another
        // field.
        for raw in [
            r#"{"pa"#,
            r#"{"path": "a/b"#,
            r#"{"path": "a/b.txt", "con"#,
            r#"{"path": "a/b.txt", "content": "#,
            r#"{"content": "abc", "path": "a/b.tx"#,
            r#"{"path": "a/b.txt", "mode": "ov"#,
            r#"{"content": "abc"#,
        ] {
            let v = salvaged(raw, "write_file");
            assert_eq!(v["__truncated"], true, "{raw}");
            assert!(v["__invalid_arguments"].is_string(), "{raw}");
        }
        // Not just cut: broken.
        let v = salvaged(r#"{"path" "a", "content": "abc"#, "write_file");
        assert_eq!(v["__truncated"], false);
    }

    #[test]
    fn the_scanner_reads_a_big_cut_off_write() {
        let body: String = (0..2000).map(|i| format!("line {i}\\n")).collect();
        let raw = format!(r#"{{"path": "big.txt", "content": "{body}lin"#);
        let v = salvaged(&raw, "write_file");
        let c = v["content"].as_str().unwrap();
        assert!(
            c.starts_with("line 0\nline 1\n") && c.ends_with("line 1999\nlin"),
            "{}",
            &c[c.len() - 20..]
        );
        assert_eq!(v[PARTIAL_KEY], true);
    }

    #[test]
    fn a_model_cannot_mark_its_own_call_as_cut_off() {
        let v = parse_tool_args(
            r#"{"path":"a","content":"x","__partial":true}"#,
            "write_file",
        );
        assert_eq!(v, serde_json::json!({"path": "a", "content": "x"}));
        // A cut after the whole content keeps its last line, whole, with no marker.
        let v = parse_tool_args(r#"{"path":"a","content":"x\nlast""#, "write_file");
        assert_eq!(v, serde_json::json!({"path": "a", "content": "x\nlast"}));
    }
}
