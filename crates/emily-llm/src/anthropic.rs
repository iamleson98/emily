//! Anthropic Messages API client (streaming, tool use, thinking, prompt caching).

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::BoxFuture;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use crate::error::LlmError;
use crate::http;
use crate::sse::{self, SseParser};
use crate::types::ToolChoice;
use crate::{
    ChatRequest, ContentPart, EventStream, LlmProvider, Message, Role, StopReason, StreamEvent,
    Usage,
};

const API_VERSION: &str = "2023-06-01";

/// Client for the Anthropic Messages API (or a compatible endpoint).
pub struct AnthropicProvider {
    id: String,
    url: String,
    client: reqwest::Client,
    headers: HeaderMap,
    first_event_timeout: Option<Duration>,
}

impl std::fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("id", &self.id)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    /// Create a provider. `base_url` is the API root without `/v1` (e.g.
    /// `https://api.anthropic.com`); `headers` are extra request headers.
    pub fn new(
        id: &str,
        base_url: &str,
        api_key: String,
        headers: BTreeMap<String, String>,
        connect_timeout: Duration,
    ) -> Result<Self, LlmError> {
        let mut map = http::header_map(&headers)?;
        let (name, value) = http::secret_header("x-api-key", &api_key)?;
        map.insert(name, value);
        map.insert(
            "anthropic-version",
            reqwest::header::HeaderValue::from_static(API_VERSION),
        );
        Ok(Self {
            id: id.to_string(),
            url: format!("{}/v1/messages", http::normalize_base(base_url)),
            client: http::build_client(connect_timeout)?,
            headers: map,
            first_event_timeout: None,
        })
    }

    /// Fail [`stream`](LlmProvider::stream) with [`LlmError::Timeout`] if no stream event has
    /// arrived within `timeout` of the call (covers connecting, response headers and the first
    /// event). Off by default. Applies to the whole call including retries.
    #[must_use]
    pub fn with_first_event_timeout(mut self, timeout: Duration) -> Self {
        self.first_event_timeout = Some(timeout);
        self
    }
}

impl LlmProvider for AnthropicProvider {
    fn stream(&self, request: ChatRequest) -> BoxFuture<'_, Result<EventStream, LlmError>> {
        async move {
            let body = build_request_body(&request);
            let started = Instant::now();
            http::with_first_event_deadline(&self.id, self.first_event_timeout, async {
                let resp = http::send_with_retry(&self.id, &request.model, || {
                    self.client
                        .post(&self.url)
                        .headers(self.headers.clone())
                        .json(&body)
                })
                .await?;
                tracing::debug!(
                    provider = %self.id,
                    model = %request.model,
                    headers_ms = started.elapsed().as_millis() as u64,
                    "response started"
                );
                Ok(sse::drive(
                    resp.bytes_stream(),
                    AnthropicStreamState::default(),
                    self.id.clone(),
                    started,
                    sse::IDLE_TIMEOUT,
                ))
            })
            .await
        }
        .boxed()
    }

    fn warm(&self) -> BoxFuture<'_, ()> {
        Box::pin(http::warm(&self.client, &self.url))
    }

    fn id(&self) -> &str {
        &self.id
    }
}

fn ephemeral() -> Value {
    json!({"type": "ephemeral"})
}

/// Translate a [`ChatRequest`] into the Messages API request body.
pub(crate) fn build_request_body(req: &ChatRequest) -> Value {
    if let Some(effort) = &req.reasoning_effort {
        tracing::debug!(
            effort,
            "reasoning_effort is not supported by the Anthropic client; ignored"
        );
    }
    let mut messages: Vec<Value> = req.messages.iter().filter_map(message_to_wire).collect();
    mark_last_block_cacheable(&mut messages);
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "stream": true,
        "messages": messages,
    });
    if !req.system.trim().is_empty() {
        body["system"] = json!([{
            "type": "text",
            "text": req.system,
            "cache_control": ephemeral(),
        }]);
    }
    if !req.tools.is_empty() {
        let last = req.tools.len() - 1;
        // A breakpoint after the core tools too: when a pack is appended to the tail, the core
        // part of the list still reads from cache (the system prompt and history behind the
        // changed tools are written again once).
        let core_last =
            (req.core_tools > 0 && req.core_tools < req.tools.len()).then(|| req.core_tools - 1);
        body["tools"] = req
            .tools
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut tool = json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                });
                if i == last || Some(i) == core_last {
                    tool["cache_control"] = ephemeral();
                }
                tool
            })
            .collect();
        if req.tool_choice == ToolChoice::None {
            body["tool_choice"] = json!({"type": "none"});
        }
    }
    if let Some(t) = req.temperature {
        body["temperature"] = http::temperature_json(t);
    }
    body
}

/// Put a cache breakpoint on the last content block of the last message, so the next request of a
/// tool loop (which resends everything) reads the whole prefix from cache. Together with the
/// system prompt, the last core tool and the last tool this makes all four breakpoints Anthropic
/// allows (the most it accepts).
/// Thinking blocks cannot carry `cache_control` and are skipped.
fn mark_last_block_cacheable(messages: &mut [Value]) {
    let Some(block) = messages
        .last_mut()
        .and_then(|m| m["content"].as_array_mut())
        .and_then(|blocks| blocks.last_mut())
    else {
        return;
    };
    if block["type"] != "thinking" {
        block["cache_control"] = ephemeral();
    }
}

fn message_to_wire(m: &Message) -> Option<Value> {
    let blocks: Vec<Value> = m
        .content
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text { text } if text.is_empty() => None,
            ContentPart::Text { text } => Some(json!({"type": "text", "text": text})),
            ContentPart::Thinking { text, signature } => signature
                .as_ref()
                .map(|sig| json!({"type": "thinking", "thinking": text, "signature": sig})),
            ContentPart::ToolUse { id, name, input } => {
                Some(json!({"type": "tool_use", "id": id, "name": name, "input": input}))
            }
            ContentPart::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => Some(json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content,
                "is_error": is_error,
            })),
        })
        .collect();
    if blocks.is_empty() {
        return None;
    }
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    Some(json!({"role": role, "content": blocks}))
}

enum Block {
    Text,
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
    /// Redacted thinking or an unknown block type: ignored.
    Other,
}

/// Pure state machine for Anthropic SSE events.
#[derive(Default)]
pub(crate) struct AnthropicStreamState {
    blocks: HashMap<u64, Block>,
    usage: Usage,
    finished: bool,
}

fn u32_of(v: &Value) -> u32 {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

fn map_stop_reason(s: &str) -> StopReason {
    match s {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "refusal" => StopReason::Refusal,
        _ => StopReason::Other,
    }
}

impl AnthropicStreamState {
    /// Merge a `usage` object (from `message_start` or `message_delta`).
    fn merge_usage(&mut self, usage: &Value) {
        let cache_read = u32_of(&usage["cache_read_input_tokens"]);
        let cache_create = u32_of(&usage["cache_creation_input_tokens"]);
        if usage.get("input_tokens").is_some() {
            self.usage.input_tokens = u32_of(&usage["input_tokens"])
                .saturating_add(cache_read)
                .saturating_add(cache_create);
        }
        if usage.get("cache_read_input_tokens").is_some() {
            self.usage.cache_read_tokens = cache_read;
        }
        if usage.get("output_tokens").is_some() {
            self.usage.output_tokens = u32_of(&usage["output_tokens"]);
        }
    }

    /// Handle one SSE event and return the resulting stream events.
    pub(crate) fn handle(&mut self, event: &str, data: &str) -> Result<Vec<StreamEvent>, LlmError> {
        let v: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Protocol(format!("invalid JSON in `{event}` event: {e}")))?;
        let kind = v["type"].as_str().unwrap_or(event);
        let index = v["index"].as_u64().unwrap_or(0);
        let mut out = Vec::new();
        match kind {
            "message_start" => self.merge_usage(&v["message"]["usage"]),
            "content_block_start" => {
                let cb = &v["content_block"];
                let block = match cb["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = cb["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push(StreamEvent::TextDelta(t.to_string()));
                        }
                        Block::Text
                    }
                    Some("thinking") => Block::Thinking {
                        text: cb["thinking"].as_str().unwrap_or_default().to_string(),
                        signature: None,
                    },
                    Some("tool_use") => {
                        if let Some(name) = cb["name"].as_str().filter(|n| !n.is_empty()) {
                            out.push(StreamEvent::ToolStart {
                                id: cb["id"].as_str().unwrap_or_default().to_string(),
                                name: name.to_string(),
                            });
                        }
                        Block::ToolUse {
                            id: cb["id"].as_str().unwrap_or_default().to_string(),
                            name: cb["name"].as_str().unwrap_or_default().to_string(),
                            json: String::new(),
                        }
                    }
                    _ => Block::Other,
                };
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let d = &v["delta"];
                match (self.blocks.get_mut(&index), d["type"].as_str()) {
                    (Some(Block::Text), Some("text_delta")) => {
                        if let Some(t) = d["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push(StreamEvent::TextDelta(t.to_string()));
                        }
                    }
                    (Some(Block::Thinking { text, .. }), Some("thinking_delta")) => {
                        text.push_str(d["thinking"].as_str().unwrap_or_default());
                    }
                    (Some(Block::Thinking { signature, .. }), Some("signature_delta")) => {
                        signature
                            .get_or_insert_with(String::new)
                            .push_str(d["signature"].as_str().unwrap_or_default());
                    }
                    (Some(Block::ToolUse { json, .. }), Some("input_json_delta")) => {
                        json.push_str(d["partial_json"].as_str().unwrap_or_default());
                    }
                    _ => {}
                }
            }
            "content_block_stop" => match self.blocks.remove(&index) {
                Some(Block::Thinking { text, signature }) => {
                    out.push(StreamEvent::Thinking { text, signature });
                }
                Some(Block::ToolUse { id, name, json }) => {
                    let input = sse::parse_tool_args(&json, &name);
                    out.push(StreamEvent::ToolCall { id, name, input });
                }
                _ => {}
            },
            "message_delta" => {
                self.merge_usage(&v["usage"]);
                let stop = v["delta"]["stop_reason"]
                    .as_str()
                    .map_or(StopReason::Other, map_stop_reason);
                self.finished = true;
                out.push(StreamEvent::Done {
                    stop_reason: stop,
                    usage: self.usage,
                });
            }
            "message_stop" => self.finished = true,
            "ping" => {}
            "error" => return Err(stream_error(&v["error"])),
            other => tracing::trace!(event = other, "ignoring unknown Anthropic event"),
        }
        Ok(out)
    }
}

/// Convert an in-stream `error` payload into an [`LlmError`].
fn stream_error(err: &Value) -> LlmError {
    let kind = err["type"].as_str().unwrap_or("error");
    let message = err["message"].as_str().unwrap_or("unknown error");
    let status = match kind {
        "overloaded_error" => 529,
        "rate_limit_error" => 429,
        "invalid_request_error" => 400,
        "not_found_error" => 404,
        "request_too_large" => 413,
        _ => 500,
    };
    LlmError::Api {
        provider: "anthropic".into(),
        status,
        message: format!("{kind}: {message}"),
    }
}

impl SseParser for AnthropicStreamState {
    fn on_event(&mut self, event: &str, data: &str) -> Result<Vec<StreamEvent>, LlmError> {
        self.handle(event, data)
    }

    fn on_end(&mut self) -> Result<Vec<StreamEvent>, LlmError> {
        if self.finished {
            Ok(Vec::new())
        } else {
            Err(LlmError::Protocol(
                "Anthropic stream ended before message completed".into(),
            ))
        }
    }

    fn is_finished(&self) -> bool {
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolSpec;
    use bytes::Bytes;
    use futures::StreamExt;

    /// Split a recorded SSE transcript into (event, data) pairs and run it through the parser.
    /// The events without the early `ToolStart` markers (see `tool_start_is_announced_early`).
    fn run(transcript: &str) -> Result<Vec<StreamEvent>, LlmError> {
        Ok(run_all(transcript)?
            .into_iter()
            .filter(|e| !matches!(e, StreamEvent::ToolStart { .. }))
            .collect())
    }

    fn run_all(transcript: &str) -> Result<Vec<StreamEvent>, LlmError> {
        let mut st = AnthropicStreamState::default();
        let mut out = Vec::new();
        for frame in transcript.trim().split("\n\n") {
            let mut event = "message";
            let mut data = String::new();
            for line in frame.lines() {
                if let Some(e) = line.strip_prefix("event: ") {
                    event = e;
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data.push_str(d);
                }
            }
            out.extend(st.handle(event, &data)?);
        }
        Ok(out)
    }

    #[test]
    fn tool_start_is_announced_early() {
        let evs = run_all(TEXT_AND_TOOLS).unwrap();
        let starts: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolStart { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(starts, ["get_weather", "get_time"]);
        // Each start comes before its call.
        let pos = |f: &dyn Fn(&StreamEvent) -> bool| evs.iter().position(f).unwrap();
        assert!(
            pos(&|e| matches!(e, StreamEvent::ToolStart { name, .. } if name == "get_weather"))
                < pos(
                    &|e| matches!(e, StreamEvent::ToolCall { name, .. } if name == "get_weather")
                )
        );
    }

    const TEXT_AND_TOOLS: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-haiku-5-5","stop_reason":null,"usage":{"input_tokens":25,"cache_creation_input_tokens":0,"cache_read_input_tokens":2000,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: ping
data: {"type":"ping"}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Let me "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"check."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01","name":"get_weather","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"city\": \"Par"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"is\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_02","name":"get_time","input":{}}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":42}}

event: message_stop
data: {"type":"message_stop"}"#;

    #[test]
    fn text_and_multiple_tool_calls() {
        let evs = run(TEXT_AND_TOOLS).unwrap();
        assert_eq!(
            evs,
            vec![
                StreamEvent::TextDelta("Let me ".into()),
                StreamEvent::TextDelta("check.".into()),
                StreamEvent::ToolCall {
                    id: "toolu_01".into(),
                    name: "get_weather".into(),
                    input: json!({"city": "Paris"})
                },
                StreamEvent::ToolCall {
                    id: "toolu_02".into(),
                    name: "get_time".into(),
                    input: json!({})
                },
                StreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: Usage {
                        input_tokens: 2025,
                        output_tokens: 42,
                        cache_read_tokens: 2000,
                        ..Usage::default()
                    }
                },
            ]
        );
    }

    #[test]
    fn thinking_with_signature() {
        let t = r#"event: message_start
data: {"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"The user "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"wants X."}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EqQB"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"CkYI"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Done."}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}

event: message_stop
data: {"type":"message_stop"}"#;
        let evs = run(t).unwrap();
        assert_eq!(evs.len(), 3);
        assert_eq!(
            evs[0],
            StreamEvent::Thinking {
                text: "The user wants X.".into(),
                signature: Some("EqQBCkYI".into())
            }
        );
        assert_eq!(evs[1], StreamEvent::TextDelta("Done.".into()));
        assert!(matches!(
            evs[2],
            StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 7,
                    ..
                }
            }
        ));
    }

    #[test]
    fn error_event_is_an_error() {
        let t = r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: error
data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        match run(t) {
            Err(LlmError::Api {
                status: 529,
                message,
                ..
            }) => assert!(message.contains("Overloaded")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn malformed_tool_json_is_flagged_invalid() {
        let t = r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"x","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"a\": 1, \"b"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}"#;
        let evs = run(t).unwrap();
        let [StreamEvent::ToolCall { id, name, input }] = &evs[..] else {
            panic!("{evs:?}")
        };
        assert_eq!((id.as_str(), name.as_str()), ("t1", "x"));
        assert!(input["__invalid_arguments"].is_string());
        assert_eq!(input["__truncated"], true);
    }

    #[test]
    fn invalid_event_json_is_protocol_error() {
        assert!(matches!(
            run("event: x\ndata: {nope"),
            Err(LlmError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn truncated_stream_is_an_error_through_the_driver() {
        #[derive(Debug)]
        struct E;
        impl From<E> for LlmError {
            fn from(_: E) -> Self {
                LlmError::Protocol("transport".into())
            }
        }
        let bytes = futures::stream::iter(vec![Ok::<_, E>(Bytes::from_static(
            b"event: ping\ndata: {\"type\":\"ping\"}\n\n",
        ))]);
        let s = sse::drive(
            bytes,
            AnthropicStreamState::default(),
            "anthropic".into(),
            Instant::now(),
            sse::IDLE_TIMEOUT,
        );
        let out: Vec<_> = s.collect().await;
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Err(LlmError::Protocol(_))));
    }

    fn sample_request() -> ChatRequest {
        ChatRequest {
            core_tools: 0,
            tool_choice: crate::types::ToolChoice::Auto,
            model: "claude-haiku-5-5".into(),
            system: "Be brief.".into(),
            messages: vec![
                Message::user_text("Weather in Paris?"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentPart::Thinking {
                            text: "hmm".into(),
                            signature: Some("sig".into()),
                        },
                        ContentPart::Text {
                            text: "Checking".into(),
                        },
                        ContentPart::ToolUse {
                            id: "toolu_1".into(),
                            name: "get_weather".into(),
                            input: json!({"city": "Paris"}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentPart::ToolResult {
                        tool_use_id: "toolu_1".into(),
                        content: "boom".into(),
                        is_error: true,
                    }],
                },
            ],
            tools: vec![
                ToolSpec {
                    name: "a".into(),
                    description: "A".into(),
                    input_schema: json!({"type": "object"}),
                },
                ToolSpec {
                    name: "b".into(),
                    description: "B".into(),
                    input_schema: json!({"type": "object"}),
                },
            ],
            max_tokens: 512,
            temperature: Some(0.5),
            reasoning_effort: None,
        }
    }

    #[test]
    fn a_breakpoint_follows_the_core_tools_and_the_total_stays_within_four() {
        let mut req = sample_request();
        let extra = |name: &str| ToolSpec {
            name: name.into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
        };
        req.tools.push(extra("loaded_a"));
        req.tools.push(extra("loaded_b"));
        let marked = |b: &Value| -> Vec<usize> {
            (0..b["tools"].as_array().unwrap().len())
                .filter(|&i| b["tools"][i].get("cache_control").is_some())
                .collect()
        };
        // No tail: only the last tool.
        let b = build_request_body(&req);
        assert_eq!(marked(&b), [3]);
        // Two core tools, two appended: the last core tool and the last tool.
        req.core_tools = 2;
        let b = build_request_body(&req);
        assert_eq!(marked(&b), [1, 3]);
        // System + two tool breakpoints + the last message block: four, the most allowed.
        let text = b.to_string();
        assert_eq!(text.matches("cache_control").count(), 4);
    }

    #[test]
    fn request_body_shape() {
        let b = build_request_body(&sample_request());
        assert_eq!(b["model"], "claude-haiku-5-5");
        assert_eq!(b["stream"], true);
        assert_eq!(b["max_tokens"], 512);
        assert_eq!(b["temperature"], 0.5);
        assert_eq!(
            b["system"],
            json!([{"type":"text","text":"Be brief.","cache_control":{"type":"ephemeral"}}])
        );
        assert!(b["tools"][0].get("cache_control").is_none());
        assert_eq!(b["tools"][1]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(b["tools"][1]["input_schema"], json!({"type": "object"}));

        let m = &b["messages"];
        assert_eq!(
            m[0],
            json!({"role":"user","content":[{"type":"text","text":"Weather in Paris?"}]})
        );
        assert_eq!(
            m[1]["content"],
            json!([
                {"type":"thinking","thinking":"hmm","signature":"sig"},
                {"type":"text","text":"Checking"},
                {"type":"tool_use","id":"toolu_1","name":"get_weather","input":{"city":"Paris"}}
            ])
        );
        // Only the last block of the last message carries the third cache breakpoint.
        assert_eq!(
            m[2],
            json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":"toolu_1","content":"boom","is_error":true,
                 "cache_control":{"type":"ephemeral"}}
            ]})
        );
    }

    fn breakpoints(v: &Value) -> usize {
        match v {
            Value::Object(m) => {
                usize::from(m.contains_key("cache_control"))
                    + m.values().map(breakpoints).sum::<usize>()
            }
            Value::Array(a) => a.iter().map(breakpoints).sum(),
            _ => 0,
        }
    }

    #[test]
    fn last_message_breakpoint_stays_within_the_limit_of_four() {
        let b = build_request_body(&sample_request());
        assert_eq!(breakpoints(&b), 3, "system + last tool + last message");
        assert!(
            b["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert!(
            b["messages"][1]["content"][2]
                .get("cache_control")
                .is_none()
        );

        // A plain text last message, with several blocks: only the final block is marked.
        let mut r = sample_request();
        r.messages = vec![Message {
            role: Role::User,
            content: vec![
                ContentPart::Text { text: "one".into() },
                ContentPart::Text { text: "two".into() },
            ],
        }];
        let b = build_request_body(&r);
        let blocks = &b["messages"][0]["content"];
        assert!(blocks[0].get("cache_control").is_none());
        assert_eq!(blocks[1]["cache_control"], json!({"type": "ephemeral"}));

        // No messages, or a thinking-only tail: nothing to mark, never a panic.
        r.messages.clear();
        assert_eq!(breakpoints(&build_request_body(&r)), 2);
        let mut msgs = vec![
            json!({"role":"assistant","content":[{"type":"thinking","thinking":"x","signature":"s"}]}),
        ];
        mark_last_block_cacheable(&mut msgs);
        assert_eq!(breakpoints(&json!(msgs)), 0);
    }

    #[tokio::test]
    async fn first_event_timeout_fails_with_timeout_when_the_server_is_silent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _held = listener.accept().await;
            std::future::pending::<()>().await;
        });
        let p = AnthropicProvider::new(
            "anthropic",
            &base,
            "k".into(),
            BTreeMap::new(),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(p.first_event_timeout.is_none());
        let p = p.with_first_event_timeout(Duration::from_millis(150));
        let started = Instant::now();
        let res = p.stream(sample_request()).await;
        assert!(matches!(res, Err(LlmError::Timeout { ref provider }) if provider == "anthropic"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn request_body_omits_empty_pieces() {
        let mut r = sample_request();
        r.system.clear();
        r.tools.clear();
        r.temperature = None;
        r.messages = vec![
            Message::user_text("hi"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentPart::Thinking {
                        text: "x".into(),
                        signature: None,
                    },
                    ContentPart::Text {
                        text: String::new(),
                    },
                ],
            },
        ];
        let b = build_request_body(&r);
        assert!(b.get("system").is_none());
        assert!(b.get("tools").is_none());
        assert!(b.get("temperature").is_none());
        assert_eq!(b["messages"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn provider_construction() {
        let p = AnthropicProvider::new(
            "anthropic",
            "https://api.anthropic.com/",
            "sk-test".into(),
            BTreeMap::new(),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(p.url, "https://api.anthropic.com/v1/messages");
        assert_eq!(p.headers["anthropic-version"], "2023-06-01");
        assert!(p.headers["x-api-key"].is_sensitive());
        assert!(!format!("{p:?}").contains("sk-test"));
    }
}
