//! OpenAI Chat Completions client, for OpenAI and every compatible server
//! (Gemini, Groq, OpenRouter, DeepSeek, xAI, Mistral, Ollama, LM Studio…).

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::BoxFuture;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde_json::{Value, json};

use crate::dsml::DsmlFilter;
use crate::error::LlmError;
use crate::http;
use crate::sse::{self, SseParser};
use crate::types::ToolChoice;
use crate::{
    ChatRequest, ContentPart, EventStream, LlmProvider, Message, Role, StopReason, StreamEvent,
    Usage,
};

/// Client for an OpenAI-compatible `/chat/completions` endpoint.
pub struct OpenAiCompatProvider {
    id: String,
    url: String,
    client: reqwest::Client,
    headers: HeaderMap,
    first_event_timeout: Option<Duration>,
}

impl std::fmt::Debug for OpenAiCompatProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatProvider")
            .field("id", &self.id)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl OpenAiCompatProvider {
    /// Create a provider. `base_url` includes the version path (e.g. `https://api.openai.com/v1`);
    /// `api_key` is optional for local servers; `headers` are extra request headers.
    pub fn new(
        id: &str,
        base_url: &str,
        api_key: Option<String>,
        headers: BTreeMap<String, String>,
        connect_timeout: Duration,
    ) -> Result<Self, LlmError> {
        let mut map = http::header_map(&headers)?;
        if let Some(key) = api_key.filter(|k| !k.is_empty()) {
            let mut v = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| {
                LlmError::Config("API key contains characters not allowed in a header".into())
            })?;
            v.set_sensitive(true);
            map.insert(AUTHORIZATION, v);
        }
        Ok(Self {
            id: id.to_string(),
            url: format!("{}/chat/completions", http::normalize_base(base_url)),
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

impl LlmProvider for OpenAiCompatProvider {
    fn stream(&self, request: ChatRequest) -> BoxFuture<'_, Result<EventStream, LlmError>> {
        async move {
            let body = build_request_body(&self.id, &request);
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
                    OpenAiStreamState::new(&self.id),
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

/// Translate a [`ChatRequest`] into a Chat Completions request body.
pub(crate) fn build_request_body(provider_id: &str, req: &ChatRequest) -> Value {
    let mut messages = Vec::new();
    if !req.system.trim().is_empty() {
        messages.push(json!({"role": "system", "content": req.system}));
    }
    for m in &req.messages {
        push_message(&mut messages, m);
    }
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    let cap = if provider_id == "openai" {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    body[cap] = json!(req.max_tokens);
    if let Some(effort) = req.reasoning_effort.as_deref().filter(|e| !e.is_empty()) {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(t) = req.temperature {
        body["temperature"] = http::temperature_json(t);
    }
    if !req.tools.is_empty() {
        body["tools"] = req
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                }})
            })
            .collect();
        if req.tool_choice == ToolChoice::None {
            body["tool_choice"] = json!("none");
        }
    }
    body
}

fn push_message(out: &mut Vec<Value>, m: &Message) {
    match m.role {
        Role::User => {
            // Tool results must directly follow the assistant tool_calls message, so they go first.
            let mut text = String::new();
            for p in &m.content {
                match p {
                    ContentPart::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => out.push(
                        json!({"role": "tool", "tool_call_id": tool_use_id, "content": content}),
                    ),
                    ContentPart::Text { text: t } => text.push_str(t),
                    _ => {}
                }
            }
            if !text.is_empty() {
                out.push(json!({"role": "user", "content": text}));
            }
        }
        Role::Assistant => {
            let mut text = String::new();
            let mut reasoning: Option<String> = None;
            let mut calls = Vec::new();
            for p in &m.content {
                match p {
                    ContentPart::Text { text: t } => text.push_str(t),
                    ContentPart::Thinking { text: t, .. } => {
                        reasoning.get_or_insert_with(String::new).push_str(t);
                    }
                    ContentPart::ToolUse { id, name, input } => calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": input.to_string()},
                    })),
                    ContentPart::ToolResult { .. } => {}
                }
            }
            if text.is_empty() && reasoning.is_none() && calls.is_empty() {
                return;
            }
            let content = if text.is_empty() && !calls.is_empty() {
                Value::Null
            } else {
                Value::String(text)
            };
            let mut msg = json!({"role": "assistant", "content": content});
            if let Some(r) = reasoning {
                msg["reasoning_content"] = Value::String(r);
            }
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(calls);
            }
            out.push(msg);
        }
    }
}

#[derive(Default)]
struct PendingCall {
    id: String,
    name: String,
    args: String,
    /// A `ToolStart` was emitted for it.
    announced: bool,
}

/// Pure state machine for Chat Completions SSE chunks.
pub(crate) struct OpenAiStreamState {
    provider: String,
    reasoning: String,
    calls: std::collections::BTreeMap<usize, PendingCall>,
    /// Indices seen so far, to number providers that omit `index`.
    seen: BTreeSet<usize>,
    last_index: usize,
    emitted_calls: bool,
    /// Catches DeepSeek's tool-call markup written as plain text; only for DeepSeek.
    dsml: Option<DsmlFilter>,
    stop: Option<StopReason>,
    usage: Usage,
    finished: bool,
}

fn u32_of(v: &Value) -> u32 {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

fn map_finish_reason(s: &str) -> StopReason {
    match s {
        "stop" => StopReason::EndTurn,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        _ => StopReason::Other,
    }
}

impl OpenAiStreamState {
    /// New state for the provider named `provider` (used in error messages).
    pub(crate) fn new(provider: &str) -> Self {
        Self {
            provider: provider.to_string(),
            reasoning: String::new(),
            calls: BTreeMap::new(),
            seen: BTreeSet::new(),
            last_index: 0,
            emitted_calls: false,
            dsml: (provider == "deepseek").then(DsmlFilter::default),
            stop: None,
            usage: Usage::default(),
            finished: false,
        }
    }

    fn merge_usage(&mut self, u: &Value) {
        if !u.is_object() {
            return;
        }
        self.usage.input_tokens = u32_of(&u["prompt_tokens"]);
        self.usage.output_tokens = u32_of(&u["completion_tokens"]);
        self.usage.reasoning_tokens = u32_of(&u["completion_tokens_details"]["reasoning_tokens"]);
        // OpenAI: prompt_tokens_details.cached_tokens; DeepSeek: prompt_cache_hit_tokens.
        let cached = &u["prompt_tokens_details"]["cached_tokens"];
        self.usage.cache_read_tokens = if cached.is_null() {
            u32_of(&u["prompt_cache_hit_tokens"])
        } else {
            u32_of(cached)
        };
    }

    /// Emit the accumulated reasoning and tool calls (idempotent).
    fn flush(&mut self, out: &mut Vec<StreamEvent>) {
        let (held, dsml_calls) = self
            .dsml
            .as_mut()
            .map(DsmlFilter::finish)
            .unwrap_or_default();
        if !held.is_empty() {
            out.push(StreamEvent::TextDelta(held));
        }
        // Native tool calls win; the markup text was already dropped.
        let native = self.calls.values().any(|c| !c.name.is_empty());
        if !native {
            for (i, call) in dsml_calls.into_iter().enumerate() {
                self.emitted_calls = true;
                out.push(StreamEvent::ToolCall {
                    id: format!("dsml_{i}"),
                    name: call.name,
                    input: call.input,
                });
            }
        }
        if !self.reasoning.is_empty() {
            out.push(StreamEvent::Thinking {
                text: std::mem::take(&mut self.reasoning),
                signature: None,
            });
        }
        for (index, call) in std::mem::take(&mut self.calls) {
            if call.name.is_empty() {
                tracing::warn!(provider = %self.provider, index, "dropping tool call without a name");
                continue;
            }
            let id = if call.id.is_empty() {
                format!("call_{index}")
            } else {
                call.id
            };
            let input = sse::parse_tool_args(&call.args, &call.name);
            self.emitted_calls = true;
            out.push(StreamEvent::ToolCall {
                id,
                name: call.name,
                input,
            });
        }
    }

    fn finish(&mut self, out: &mut Vec<StreamEvent>) {
        self.flush(out);
        let mut stop = self.stop.unwrap_or(StopReason::EndTurn);
        // Some providers report "stop" even when they emitted tool calls.
        if self.emitted_calls && matches!(stop, StopReason::EndTurn | StopReason::Other) {
            stop = StopReason::ToolUse;
        }
        self.finished = true;
        out.push(StreamEvent::Done {
            stop_reason: stop,
            usage: self.usage,
        });
    }

    /// Returns a [`StreamEvent::ToolStart`] the first time a call has a name.
    fn apply_tool_call_delta(&mut self, tc: &Value) -> Option<StreamEvent> {
        let id = tc["id"].as_str().filter(|s| !s.is_empty());
        let index = match tc["index"].as_u64().and_then(|i| usize::try_from(i).ok()) {
            Some(i) => i,
            None if id.is_some() => self.seen.last().map_or(0, |i| i + 1),
            None => self.last_index,
        };
        self.seen.insert(index);
        self.last_index = index;
        let call = self.calls.entry(index).or_default();
        if let Some(id) = id {
            call.id = id.to_string();
        }
        if let Some(name) = tc["function"]["name"].as_str() {
            call.name.push_str(name);
        }
        if let Some(args) = tc["function"]["arguments"].as_str() {
            call.args.push_str(args);
        }
        if !call.announced && !call.name.is_empty() {
            call.announced = true;
            return Some(StreamEvent::ToolStart {
                id: call.id.clone(),
                name: call.name.clone(),
            });
        }
        None
    }

    /// Handle one SSE `data` payload and return the resulting stream events.
    pub(crate) fn handle(&mut self, data: &str) -> Result<Vec<StreamEvent>, LlmError> {
        let data = data.trim();
        let mut out = Vec::new();
        if data == "[DONE]" {
            self.finish(&mut out);
            return Ok(out);
        }
        if data.is_empty() {
            return Ok(out);
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Protocol(format!("invalid JSON chunk: {e}")))?;
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let message = match err {
                Value::String(s) => s.clone(),
                _ => err["message"]
                    .as_str()
                    .unwrap_or("unknown error")
                    .to_string(),
            };
            let status = err["code"]
                .as_u64()
                .and_then(|c| u16::try_from(c).ok())
                .unwrap_or(500);
            return Err(LlmError::Api {
                provider: self.provider.clone(),
                status,
                message,
            });
        }
        self.merge_usage(&v["usage"]);
        let Some(choice) = v["choices"].get(0) else {
            return Ok(out);
        };
        let delta = &choice["delta"];
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            let pushed = match &mut self.dsml {
                Some(filter) => filter.push(t),
                None => crate::dsml::Pushed {
                    text: t.to_owned(),
                    started: Vec::new(),
                },
            };
            if !pushed.text.is_empty() {
                out.push(StreamEvent::TextDelta(pushed.text));
            }
            if self.calls.is_empty() {
                for (id, name) in pushed.started {
                    out.push(StreamEvent::ToolStart { id, name });
                }
            }
        }
        // DeepSeek and others use `reasoning_content`; OpenRouter uses `reasoning`.
        let reasoning = delta["reasoning_content"]
            .as_str()
            .or_else(|| delta["reasoning"].as_str());
        if let Some(r) = reasoning {
            self.reasoning.push_str(r);
        }
        if let Some(tcs) = delta["tool_calls"].as_array() {
            for tc in tcs {
                out.extend(self.apply_tool_call_delta(tc));
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.stop = Some(map_finish_reason(reason));
            self.flush(&mut out);
        }
        Ok(out)
    }
}

impl SseParser for OpenAiStreamState {
    fn on_event(&mut self, _event: &str, data: &str) -> Result<Vec<StreamEvent>, LlmError> {
        self.handle(data)
    }

    fn on_end(&mut self) -> Result<Vec<StreamEvent>, LlmError> {
        // Some servers close the connection without `[DONE]`.
        let mut out = Vec::new();
        if !self.finished {
            self.finish(&mut out);
        }
        Ok(out)
    }

    fn is_finished(&self) -> bool {
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolSpec;

    /// The events without the early `ToolStart` markers (see `tool_start_comes_with_the_name`).
    fn run(provider: &str, data_lines: &[&str]) -> Result<Vec<StreamEvent>, LlmError> {
        Ok(run_all(provider, data_lines)?
            .into_iter()
            .filter(|e| !matches!(e, StreamEvent::ToolStart { .. }))
            .collect())
    }

    fn run_all(provider: &str, data_lines: &[&str]) -> Result<Vec<StreamEvent>, LlmError> {
        let mut st = OpenAiStreamState::new(provider);
        let mut out = Vec::new();
        for d in data_lines {
            out.extend(st.on_event("message", d)?);
            if st.is_finished() {
                return Ok(out);
            }
        }
        out.extend(st.on_end()?);
        Ok(out)
    }

    #[test]
    fn text_with_usage_only_final_chunk() {
        let evs = run(
            "groq",
            &[
                r#"{"id":"1","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#,
                r#"{"id":"1","choices":[{"index":0,"delta":{"content":"Hel"},"finish_reason":null}]}"#,
                r#"{"id":"1","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}"#,
                r#"{"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                r#"{"id":"1","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15,"prompt_tokens_details":{"cached_tokens":8}}}"#,
                "[DONE]",
            ],
        )
        .unwrap();
        assert_eq!(
            evs,
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::TextDelta("lo".into()),
                StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage {
                        input_tokens: 12,
                        output_tokens: 3,
                        cache_read_tokens: 8,
                        ..Usage::default()
                    }
                },
            ]
        );
    }

    fn content_chunk(t: &str) -> String {
        json!({"choices":[{"delta":{"content":t}}]}).to_string()
    }

    const DSML: &str = "<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"run_command\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">ls</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    fn run_content(parts: &[String], finish: &str, extra: &[&str]) -> Vec<StreamEvent> {
        let mut lines: Vec<String> = parts.iter().map(|p| content_chunk(p)).collect();
        lines.extend(extra.iter().map(|s| s.to_string()));
        lines.push(format!(
            r#"{{"choices":[{{"delta":{{}},"finish_reason":"{finish}"}}]}}"#
        ));
        lines.push("[DONE]".into());
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        run_all("deepseek", &refs).unwrap()
    }

    fn text_of(evs: &[StreamEvent]) -> String {
        evs.iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn dsml_text_becomes_a_tool_call() {
        let full = format!("Starting. {DSML}");
        let parts: Vec<String> = full.chars().map(String::from).collect();
        let evs = run_content(&parts, "stop", &[]);
        assert_eq!(text_of(&evs), "Starting. ");
        assert!(
            matches!(evs.iter().find(|e| matches!(e, StreamEvent::ToolStart { .. })),
                Some(StreamEvent::ToolStart { id, name }) if id == "dsml_0" && name == "run_command")
        );
        let calls: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall { id, name, input } => Some((id, name, input)),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "dsml_0");
        assert_eq!(calls[0].2["command"], "ls");
        assert!(matches!(
            evs.last(),
            Some(StreamEvent::Done {
                stop_reason: StopReason::ToolUse,
                ..
            })
        ));
    }

    #[test]
    fn dsml_markup_is_only_hunted_for_deepseek() {
        let lines = [
            content_chunk(DSML),
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#.into(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let evs = run_all("groq", &refs).unwrap();
        assert_eq!(text_of(&evs), DSML);
        assert!(
            !evs.iter()
                .any(|e| matches!(e, StreamEvent::ToolCall { .. }))
        );
    }

    #[test]
    fn truncated_dsml_is_flagged_like_truncated_json() {
        let cut = &DSML[..DSML.find("ls</").unwrap() + 2];
        let evs = run_content(&[cut.to_string()], "length", &[]);
        let call = evs
            .iter()
            .find_map(|e| match e {
                StreamEvent::ToolCall { input, .. } => Some(input),
                _ => None,
            })
            .unwrap();
        assert_eq!(call["__truncated"], true);
    }

    #[test]
    fn native_calls_win_over_dsml_text() {
        let native = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"run_command","arguments":"{\"command\":\"pwd\"}"}}]}}]}"#;
        let evs = run_content(&[format!("ok {DSML}")], "tool_calls", &[native]);
        assert_eq!(text_of(&evs), "ok ");
        let ids: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["c1"]);
    }

    #[test]
    fn tool_start_comes_with_the_name_before_the_arguments_finish() {
        let evs = run_all(
            "deepseek",
            &[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"run_command","arguments":""}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"command\":"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]}}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                "[DONE]",
            ],
        )
        .unwrap();
        // Exactly one start, first, then the call, then Done.
        assert!(
            matches!(&evs[0], StreamEvent::ToolStart { id, name } if id == "c1" && name == "run_command"),
            "{evs:?}"
        );
        assert!(matches!(&evs[1], StreamEvent::ToolCall { .. }), "{evs:?}");
        assert!(matches!(&evs[2], StreamEvent::Done { .. }), "{evs:?}");
        assert_eq!(evs.len(), 3);
    }

    #[test]
    fn multiple_tool_calls_in_index_order() {
        let evs = run(
            "openai",
            &[
                r#"{"choices":[{"delta":{"content":"Sure. "}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"get_time","arguments":""}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"get_weather","arguments":""}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{\"tz\":\"UTC\"}"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Paris\"}"}}]}}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":20}}"#,
                "[DONE]",
            ],
        )
        .unwrap();
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0], StreamEvent::TextDelta("Sure. ".into()));
        assert_eq!(
            evs[1],
            StreamEvent::ToolCall {
                id: "call_a".into(),
                name: "get_weather".into(),
                input: json!({"city": "Paris"})
            }
        );
        assert_eq!(
            evs[2],
            StreamEvent::ToolCall {
                id: "call_b".into(),
                name: "get_time".into(),
                input: json!({"tz": "UTC"})
            }
        );
        assert_eq!(
            evs[3],
            StreamEvent::Done {
                stop_reason: StopReason::ToolUse,
                usage: Usage {
                    input_tokens: 50,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    ..Usage::default()
                }
            }
        );
    }

    #[test]
    fn deepseek_reasoning_then_tool_calls_with_stop() {
        let evs = run(
            "deepseek",
            &[
                r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":null,"reasoning_content":""}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":null,"reasoning_content":"User wants "}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":null,"reasoning_content":"the weather."}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"","tool_calls":[{"index":0,"id":"call_0_x","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Hue\"}"}}]}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":""},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":9,"prompt_cache_hit_tokens":64,"prompt_cache_miss_tokens":36}}"#,
                "[DONE]",
            ],
        )
        .unwrap();
        assert_eq!(
            evs,
            vec![
                StreamEvent::Thinking {
                    text: "User wants the weather.".into(),
                    signature: None
                },
                StreamEvent::ToolCall {
                    id: "call_0_x".into(),
                    name: "get_weather".into(),
                    input: json!({"city": "Hue"})
                },
                StreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: Usage {
                        input_tokens: 100,
                        output_tokens: 9,
                        cache_read_tokens: 64,
                        ..Usage::default()
                    }
                },
            ]
        );
    }

    #[test]
    fn malformed_args_flagged_and_empty_args_become_empty_object() {
        let evs = run(
            "groq",
            &[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"a","arguments":"{\"x\": "}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"b"}}]}}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            ],
        )
        .unwrap();
        // No [DONE]: the stream end still yields Done.
        assert_eq!(evs.len(), 3);
        assert_eq!(
            evs[0],
            StreamEvent::ToolCall {
                id: "c1".into(),
                name: "a".into(),
                input: {
                    let StreamEvent::ToolCall { input, .. } = &evs[0] else {
                        panic!()
                    };
                    assert!(input["__invalid_arguments"].is_string());
                    assert_eq!(input["__truncated"], true);
                    input.clone()
                }
            }
        );
        assert_eq!(
            evs[1],
            StreamEvent::ToolCall {
                id: "c2".into(),
                name: "b".into(),
                input: json!({})
            }
        );
        assert!(matches!(
            evs[2],
            StreamEvent::Done {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));
    }

    #[test]
    fn missing_indices_and_ids() {
        let evs = run(
            "ollama",
            &[
                r#"{"choices":[{"delta":{"tool_calls":[{"id":"","function":{"name":"a","arguments":"{}"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"id":"","function":{"name":"b","arguments":"{}"}}]}}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ],
        )
        .unwrap();
        // Empty ids do not count as new calls without an index, so they merge; names concatenate.
        // Real servers that omit index always send a non-empty id per call:
        assert_eq!(evs.len(), 2);
        let evs = run(
            "ollama",
            &[
                r#"{"choices":[{"delta":{"tool_calls":[{"id":"x","function":{"name":"a","arguments":"{}"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"id":"y","function":{"name":"b","arguments":"{}"}}]}}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            ],
        )
        .unwrap();
        assert!(
            matches!(&evs[0], StreamEvent::ToolCall { id, name, .. } if id == "x" && name == "a")
        );
        assert!(
            matches!(&evs[1], StreamEvent::ToolCall { id, name, .. } if id == "y" && name == "b")
        );
    }

    #[test]
    fn finish_reason_mapping() {
        for (reason, want) in [
            ("stop", StopReason::EndTurn),
            ("length", StopReason::MaxTokens),
            ("content_filter", StopReason::Refusal),
            ("weird", StopReason::Other),
        ] {
            let chunk = format!(
                r#"{{"choices":[{{"delta":{{"content":"x"}},"finish_reason":"{reason}"}}]}}"#
            );
            let evs = run("p", &[&chunk, "[DONE]"]).unwrap();
            assert!(
                matches!(evs.last(), Some(StreamEvent::Done { stop_reason, .. }) if *stop_reason == want),
                "{reason}"
            );
        }
    }

    #[test]
    fn error_chunk_is_an_error() {
        match run(
            "openrouter",
            &[r#"{"error":{"message":"Provider disconnected","code":502}}"#],
        ) {
            Err(LlmError::Api {
                status: 502,
                message,
                provider,
            }) => {
                assert_eq!(message, "Provider disconnected");
                assert_eq!(provider, "openrouter");
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(matches!(run("p", &["{oops"]), Err(LlmError::Protocol(_))));
    }

    #[test]
    fn openrouter_reasoning_field_and_keepalive_comments() {
        let evs = run(
            "openrouter",
            &[
                r#"{"choices":[{"delta":{"role":"assistant","content":"","reasoning":"hm"}}]}"#,
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ],
        )
        .unwrap();
        assert_eq!(evs[0], StreamEvent::TextDelta("ok".into()));
        assert_eq!(
            evs[1],
            StreamEvent::Thinking {
                text: "hm".into(),
                signature: None
            }
        );
    }

    fn sample_request() -> ChatRequest {
        ChatRequest {
            core_tools: 0,
            tool_choice: crate::types::ToolChoice::Auto,
            model: "deepseek-chat".into(),
            system: "Be brief.".into(),
            messages: vec![
                Message::user_text("Weather and time?"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentPart::Thinking {
                            text: "think".into(),
                            signature: None,
                        },
                        ContentPart::Text {
                            text: "Checking".into(),
                        },
                        ContentPart::ToolUse {
                            id: "call_1".into(),
                            name: "get_weather".into(),
                            input: json!({"city": "Paris"}),
                        },
                        ContentPart::ToolUse {
                            id: "call_2".into(),
                            name: "get_time".into(),
                            input: json!({}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![
                        ContentPart::ToolResult {
                            tool_use_id: "call_1".into(),
                            content: "18C".into(),
                            is_error: false,
                        },
                        ContentPart::ToolResult {
                            tool_use_id: "call_2".into(),
                            content: "boom".into(),
                            is_error: true,
                        },
                    ],
                },
            ],
            tools: vec![ToolSpec {
                name: "get_weather".into(),
                description: "Weather".into(),
                input_schema: json!({"type": "object", "properties": {}}),
            }],
            max_tokens: 256,
            temperature: None,
            reasoning_effort: None,
        }
    }

    #[test]
    fn reasoning_effort_sent_only_when_set() {
        let mut r = sample_request();
        assert!(
            build_request_body("deepseek", &r)
                .get("reasoning_effort")
                .is_none()
        );
        r.reasoning_effort = Some("none".into());
        assert_eq!(
            build_request_body("deepseek", &r)["reasoning_effort"],
            "none"
        );
    }

    #[test]
    fn usage_reports_reasoning_tokens() {
        let evs = run(
            "deepseek",
            &[
                r#"{"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#,
                r#"{"id":"1","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":100,"completion_tokens_details":{"reasoning_tokens":90}}}"#,
                "[DONE]",
            ],
        )
        .unwrap();
        match evs.last() {
            Some(StreamEvent::Done { usage, .. }) => {
                assert_eq!((usage.output_tokens, usage.reasoning_tokens), (100, 90));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn request_body_shape() {
        let b = build_request_body("deepseek", &sample_request());
        assert_eq!(b["stream"], true);
        assert_eq!(b["stream_options"], json!({"include_usage": true}));
        assert_eq!(b["max_tokens"], 256);
        assert!(b.get("max_completion_tokens").is_none());
        assert!(b.get("temperature").is_none());
        assert_eq!(
            b["tools"],
            json!([{"type":"function","function":{
                "name":"get_weather","description":"Weather",
                "parameters":{"type":"object","properties":{}}}}])
        );
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m.len(), 5);
        assert_eq!(m[0], json!({"role":"system","content":"Be brief."}));
        assert_eq!(m[1], json!({"role":"user","content":"Weather and time?"}));
        assert_eq!(m[2]["role"], "assistant");
        assert_eq!(m[2]["content"], "Checking");
        assert_eq!(m[2]["reasoning_content"], "think");
        assert_eq!(m[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(m[2]["tool_calls"][0]["type"], "function");
        assert_eq!(m[2]["tool_calls"][0]["function"]["name"], "get_weather");
        assert_eq!(
            m[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"city":"Paris"}"#
        );
        assert_eq!(m[2]["tool_calls"][1]["function"]["arguments"], "{}");
        assert_eq!(
            m[3],
            json!({"role":"tool","tool_call_id":"call_1","content":"18C"})
        );
        assert_eq!(
            m[4],
            json!({"role":"tool","tool_call_id":"call_2","content":"boom"})
        );
    }

    #[test]
    fn openai_uses_max_completion_tokens_and_omits_empty_pieces() {
        let mut r = sample_request();
        r.tools.clear();
        r.system.clear();
        r.temperature = Some(0.2);
        r.messages = vec![
            Message::user_text("hi"),
            Message {
                role: Role::Assistant,
                content: vec![ContentPart::ToolUse {
                    id: "c".into(),
                    name: "t".into(),
                    input: json!({}),
                }],
            },
        ];
        let b = build_request_body("openai", &r);
        assert_eq!(b["max_completion_tokens"], 256);
        assert!(b.get("max_tokens").is_none());
        assert!(b.get("tools").is_none());
        assert_eq!(b["temperature"], 0.2);
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m[0]["role"], "user");
        assert!(m[1]["content"].is_null());
        assert!(m[1].get("reasoning_content").is_none());
    }

    #[test]
    fn provider_construction() {
        let p = OpenAiCompatProvider::new(
            "groq",
            "https://api.groq.com/openai/v1/",
            Some("gsk-secret".into()),
            BTreeMap::from([("X-Title".to_string(), "emily".to_string())]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(p.url, "https://api.groq.com/openai/v1/chat/completions");
        assert!(p.headers[AUTHORIZATION].is_sensitive());
        assert_eq!(p.headers["x-title"], "emily");
        assert!(!format!("{p:?}").contains("gsk-secret"));
        let local = OpenAiCompatProvider::new(
            "ollama",
            "http://localhost:11434/v1",
            None,
            BTreeMap::new(),
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(local.headers.get(AUTHORIZATION).is_none());
    }

    #[tokio::test]
    async fn first_event_timeout_fails_with_timeout_when_the_server_is_silent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _held = listener.accept().await;
            std::future::pending::<()>().await;
        });
        let p =
            OpenAiCompatProvider::new("groq", &base, None, BTreeMap::new(), Duration::from_secs(5))
                .unwrap();
        assert!(p.first_event_timeout.is_none());
        let p = p.with_first_event_timeout(Duration::from_millis(150));
        let req = ChatRequest {
            core_tools: 0,
            tool_choice: crate::types::ToolChoice::Auto,
            model: "m".into(),
            system: String::new(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: 16,
            temperature: None,
            reasoning_effort: None,
        };
        let started = Instant::now();
        let res = p.stream(req).await;
        assert!(matches!(res, Err(LlmError::Timeout { ref provider }) if provider == "groq"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
