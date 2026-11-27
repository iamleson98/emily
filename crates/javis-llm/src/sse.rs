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
        Ok(v @ Value::Object(_)) => v,
        Ok(_) => {
            tracing::warn!(tool, "tool arguments were not a JSON object");
            invalid("tool arguments were not a JSON object".into(), false)
        }
        Err(e) => {
            tracing::warn!(tool, error = %e, "malformed tool arguments");
            invalid(e.to_string(), e.is_eof())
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
}
