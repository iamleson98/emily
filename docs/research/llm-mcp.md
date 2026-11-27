# LLM and MCP crate research (verified 2026-11-26)

Verified with `cargo check` (Rust 1.100.0, edition 2024) against the source in `~/.cargo/registry`. Scratch crate: `/private/tmp/claude-501/-Users-leminh-Library-Application-Support-Claude-scratch-workspaces-fb546c0c-144f-48a7-a1ab-380a89e8a01f-a05515be-7971-4ff1-8d39-cac9492a20fe-scratch-2026-11-26-2c0bb1/1441d9cb-4b32-4bc2-b510-05ce78d87895/scratchpad/research-llm` (bins: `mcp_client`, `genai_stream`, `sse_stream`, `sse_reqwest_es`).

## 1. Cargo.toml

```toml
[dependencies]
rmcp = { version = "3.11.0", features = ["client", "transport-child-process", "transport-streamable-http-client-reqwest"] }
genai = "0.7.5"
eventsource-stream = "0.2.3"
reqwest-eventsource = "0.6.0"            # depends on reqwest 0.12
reqwest = { version = "0.13.5", features = ["stream", "json"] }
reqwest012 = { version = "0.12", package = "reqwest", features = ["json", "stream"] }  # only if using reqwest-eventsource
futures-util = "0.3.34"
tokio = { version = "1.54.1", features = ["full"] }
serde_json = "1"
```

## 2. rmcp client (stdio child process + streamable HTTP)

Verified source: `rmcp-3.11.0/src/transport/child_process.rs` (`TokioChildProcess::new`), `src/service/client.rs` (`list_all_tools`, `call_tool`), `src/model/content.rs` (`Content::as_text`). Note: `RawContent` is not exported in 3.11; use `content.as_text()`.

```rust
use rmcp::{ServiceExt, model::CallToolRequestParams,
    transport::{ConfigureCommandExt, TokioChildProcess, StreamableHttpClientTransport}};
use tokio::process::Command;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let transport = TokioChildProcess::new(Command::new("npx").configure(|cmd| {
        cmd.arg("-y").arg("@modelcontextprotocol/server-everything");
    }))?;
    let client = ().serve(transport).await?;              // initialize handshake
    for t in client.list_all_tools().await? {              // name, description, input_schema
        println!("{} | {:?} | {}", t.name, t.description, serde_json::to_string(&*t.input_schema)?);
    }
    let args = serde_json::json!({ "message": "hi" });
    let result = client.call_tool(
        CallToolRequestParams::new("echo").with_arguments(args.as_object().cloned().unwrap()),
    ).await?;
    for c in &result.content {
        if let Some(t) = c.as_text() { println!("text: {}", t.text); }
    }
    client.cancel().await?;

    // Streamable HTTP client transport (feature transport-streamable-http-client-reqwest)
    let http = StreamableHttpClientTransport::from_uri("http://localhost:8000/mcp");
    let _http_client = ().serve(http).await?;
    Ok(())
}
```

Notes: `ServiceExt::serve` on `()` (unit client handler) is the standard client entry point. `call_tool` takes `CallToolRequestParams` (`new(name)` + `with_arguments(JsonObject)`). Tool results are `CallToolResult { content: Vec<Content>, .. }`; read text via `as_text()`.

## 3. genai streaming with tool calls

Verified: `genai-0.7.5/src/adapter/adapters/anthropic/streamer.rs` and `.../openai/streamer.rs` both emit `ChatStreamEvent::ToolCallChunk`. Anthropic streams `input_json_delta` fragments and emits the accumulated args so far. OpenAI emits per-delta fragments unless `ChatOptions::with_capture_tool_calls(true)`, in which case the chunk carries accumulated args. Tool results: `ChatMessage::from(ToolResponse::new(call_id, content))`, mapped to Anthropic `tool_result` (adapter_shared.rs:242).

```rust
use futures_util::StreamExt;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent, Tool, ToolCall, ToolResponse};
use genai::Client;
use std::collections::BTreeMap;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new()?;                                   // not Client::default()
    let weather = Tool::new("get_weather")
        .with_description("Get current weather for a city")
        .with_schema(serde_json::json!({"type":"object","properties":{"city":{"type":"string"}},
            "required":["city"],"additionalProperties":false}));
    let req = ChatRequest::new(vec![ChatMessage::user("Weather in Paris?")]).with_tools(vec![weather]);
    let opts = ChatOptions::default().with_capture_tool_calls(true);

    let mut resp = client.exec_chat_stream("claude-haiku-5-5", req.clone(), Some(&opts)).await?;
    let mut calls: BTreeMap<String, ToolCall> = BTreeMap::new();
    while let Some(ev) = resp.stream.next().await {
        match ev? {
            ChatStreamEvent::Chunk(c) => print!("{}", c.content),       // text deltas
            ChatStreamEvent::ToolCallChunk(tc) => { calls.insert(tc.tool_call.call_id.clone(), tc.tool_call); }
            ChatStreamEvent::End(end) => {
                if let Some(captured) = end.captured_into_tool_calls() {
                    calls = captured.into_iter().map(|c| (c.call_id.clone(), c)).collect();
                }
            }
            _ => {}
        }
    }
    let tool_calls: Vec<ToolCall> = calls.into_values().collect();
    let mut next = ChatRequest::new(req.messages.clone()).append_message(ChatMessage::from(tool_calls.clone()));
    for tc in &tool_calls {
        next = next.append_message(ChatMessage::from(ToolResponse::new(tc.call_id.clone(), r#"{"temp_c":18}"#)));
    }
    let _ = next; // next call: client.exec_chat_stream(model, next, Some(&opts))
    Ok(())
}
```

Verdict: genai supports streaming text plus tool calls for Anthropic and OpenAI, and the source confirms it. It is workable but awkward: `ToolCallChunk` semantics differ by provider and by `capture_tool_calls`, so you must key by `call_id` and treat each chunk as a replacement, or use `End` captured calls. Its argument type is `serde_json::Value` (a string until parsed). Verdict: **yes, usable**, but for a voice-assistant hot path a thin client over reqwest is simpler to reason about and easier to debug.

## 4. SSE from a reqwest byte stream

`eventsource-stream` 0.2.3: `Eventsource` trait on `bytes_stream()`, yields `Event { event, data, id, retry }`.

```rust
use eventsource_stream::Eventsource;
use futures_util::StreamExt;

let resp = reqwest::Client::new()
    .post("https://api.anthropic.com/v1/messages")
    .header("x-api-key", std::env::var("ANTHROPIC_API_KEY")?)
    .header("anthropic-version", "2023-06-01")
    .json(&serde_json::json!({"model":"claude-haiku-5-5","max_tokens":256,"stream":true,
        "messages":[{"role":"user","content":"hi"}]}))
    .send().await?.error_for_status()?;
let mut events = resp.bytes_stream().eventsource();
while let Some(ev) = events.next().await {
    let ev = ev?;               // EventStreamError<reqwest::Error>
    println!("{} {}", ev.event, ev.data);
}
```

`reqwest-eventsource` 0.6.0 (`EventSource::new(RequestBuilder)`, events `Event::Open` / `Event::Message(m)`, `Error::StreamEnded`) is also verified, but it needs a reqwest 0.12 `RequestBuilder` (see `reqwest012` in Cargo.toml). Prefer `eventsource-stream` with reqwest 0.13.

## 5. Anthropic Messages wire format (platform.claude.com, fetched 2026-11-26)

Headers: `x-api-key: $ANTHROPIC_API_KEY`, `anthropic-version` (current docs examples use `2026-10-21`; the snippet above uses `2023-06-01`, which the docs previously required; use `2026-10-21` for new code, as the docs now do), `content-type: application/json`. Body `"stream": true`.

SSE event order: `message_start` (message with `content: []`, `stop_reason: null`) -> `content_block_start` (index, `content_block`) -> `ping` (possible) -> `content_block_delta` (repeat) -> `content_block_stop` -> ... -> `message_delta` (`delta.stop_reason`, `usage.output_tokens`) -> `message_stop`. Each event has `event:` and `data:` lines; `error` may also appear.

- Text block: `content_block_start` with `content_block: {type:"text", text:""}`; deltas `{type:"text_delta", text:"..."}`.
- Tool block: `content_block_start` with `content_block: {type:"tool_use", id:"toolu_...", name:"get_weather", input:{}}`; deltas `{type:"input_json_delta", partial_json:"..."}`. Concatenate `partial_json` for the block, then `JSON.parse` the full string at `content_block_stop` (the first `partial_json` may be `""`). Use `json.loads`-style parsing, not string matching.
- `message_delta.delta.stop_reason`: `"end_turn"`, `"tool_use"`, `"max_tokens"`, `"refusal"`, etc. Check `refusal` before reading content.

Tool definition: `{"name": "...", "description": "...", "input_schema": {"type":"object","properties":{...},"required":[...]}}`; optional `strict: true`, `input_examples`. Name regex `^[a-zA-Z0-9_-]{1,128}$`.

Returning results: append the assistant message with its full `content` (text + `tool_use` blocks), then a user message containing all `tool_result` blocks (one message, parallel calls included):

```json
{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_...","content":"{\"temp_c\":18}","is_error":false}]}
```

Per the docs: `is_error: true` on failure. (The `tool_result` shape comes from the standard tool-use guide; the handle-tool-calls page was not fetched in full.)

## 6. OpenAI Chat Completions wire format

Source: developers.openai.com (redirect from platform.openai.com; the excerpt confirmed `finish_reason: "tool_calls"`, tool-call fields `id`, `type:"function"`, `function.name`, `function.arguments` (a JSON string), and the `role:"tool"` reply with `tool_call_id`). The streaming delta layout below is from the standard OpenAI streaming format; the streaming page was not fully read.

- Streamed chunk: `choices[0].delta.content` (text). Tool calls: `choices[0].delta.tool_calls[]`, each with `index`, and `id`/`type`/`function.name` only in the first fragment, then `function.arguments` fragments. Group by `index`.
- End: `finish_reason: "tool_calls"`.
- Return results: append the assistant message (`role:"assistant"`, `tool_calls:[...]`), then one message per call `{"role":"tool","tool_call_id":"call_...","content":"..."}`.

Endpoints using the same format (base URLs, to verify before use): OpenAI `https://api.openai.com/v1`; Groq `https://api.groq.com/openai/v1`; OpenRouter `https://openrouter.ai/api/v1`; DeepSeek `https://api.deepseek.com/v1`; Ollama `http://localhost:11434/v1`; Gemini `https://generativelanguage.googleapis.com/v1beta/openai/`. These are from memory and were not fetched; confirm each provider's docs before relying on them.

## 7. Files

- Cargo.toml, `src/bin/*.rs` in the scratch crate (all four compile with `cargo check`).
- This document: `/Users/leminh/Library/Application Support/Claude/scratch-workspaces/fb546c0c-144f-48a7-a1ab-380a89e8a01f/a05515be-7971-4ff1-8d39-cac9492a20fe/scratch-2026-11-26-2c0bb1/docs/research/llm-mcp.md`
