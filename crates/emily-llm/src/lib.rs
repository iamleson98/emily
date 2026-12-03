//! Streaming LLM clients with tool calling.
//!
//! Two wire protocols cover every supported provider:
//! - [`anthropic::AnthropicProvider`]: Anthropic Messages API.
//! - [`openai::OpenAiCompatProvider`]: OpenAI Chat Completions and compatible servers
//!   (OpenAI, Gemini, Groq, OpenRouter, DeepSeek, xAI, Mistral, Ollama, LM Studio…).
//!
//! Use [`provider_from_config`] to build one from `emily-core` config.
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod anthropic;
mod dsml;
pub mod error;
mod http;
pub mod openai;
mod sse;
pub mod types;

use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::BoxStream;

pub use error::LlmError;
/// The key a call carries when its `content` was cut off and only the part that arrived is kept.
pub use sse::PARTIAL_KEY;
pub use types::*;

/// A stream of events for one model response.
pub type EventStream = BoxStream<'static, Result<StreamEvent, LlmError>>;

/// A chat model endpoint.
///
/// Implementations retry transient failures (HTTP 429, 5xx, Anthropic 529 "overloaded",
/// connection errors) with exponential backoff *before the first event is yielded*; once
/// streaming has begun, errors are surfaced as `Err` items and the stream ends.
pub trait LlmProvider: Send + Sync {
    /// Start a streaming completion. Dropping the returned stream cancels the request.
    fn stream(&self, request: ChatRequest) -> BoxFuture<'_, Result<EventStream, LlmError>>;

    /// Human-readable provider id for logs (e.g. `"anthropic"`, `"groq"`).
    fn id(&self) -> &str;

    /// Pre-open the HTTPS connection so a request sent shortly after skips DNS/TCP/TLS setup.
    /// Called when the user starts speaking. Best effort: never fails, never costs tokens.
    fn warm(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// The fully collected result of a non-streaming call.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    /// Assistant message (text and tool-use parts in arrival order).
    pub message: Message,
    /// Why it stopped.
    pub stop_reason: StopReason,
    /// Token usage.
    pub usage: Usage,
}

/// Run a request and collect the whole response.
pub async fn complete(
    provider: &dyn LlmProvider,
    request: ChatRequest,
) -> Result<Completion, LlmError> {
    use futures::StreamExt;

    let mut stream = provider.stream(request).await?;
    let mut parts: Vec<ContentPart> = Vec::new();
    while let Some(event) = stream.next().await {
        match event? {
            StreamEvent::TextDelta(t) => match parts.last_mut() {
                Some(ContentPart::Text { text }) => text.push_str(&t),
                _ => parts.push(ContentPart::Text { text: t }),
            },
            StreamEvent::Thinking { text, signature } => {
                parts.push(ContentPart::Thinking { text, signature })
            }
            StreamEvent::ToolStart { .. } => {}
            StreamEvent::ToolCall { id, name, input } => {
                parts.push(ContentPart::ToolUse { id, name, input })
            }
            StreamEvent::Done { stop_reason, usage } => {
                return Ok(Completion {
                    message: Message {
                        role: Role::Assistant,
                        content: parts,
                    },
                    stop_reason,
                    usage,
                });
            }
        }
    }
    Err(LlmError::Protocol(
        "stream ended without a Done event".into(),
    ))
}

/// Build a provider for `provider_id` from config, resolving its API key.
pub fn provider_from_config(
    llm: &emily_core::config::LlmConfig,
    provider_id: &str,
) -> Result<Arc<dyn LlmProvider>, LlmError> {
    use emily_core::config::ProviderKind;

    let cfg = llm.resolve_provider(provider_id)?;
    let api_key = match &cfg.key_id {
        Some(key_id) => Some(emily_core::secrets::resolve(
            key_id,
            cfg.key_env.as_deref(),
        )?),
        None => None,
    };
    let timeout = std::time::Duration::from_secs(llm.connect_timeout_secs.max(1));
    Ok(match cfg.kind {
        ProviderKind::Anthropic => Arc::new(anthropic::AnthropicProvider::new(
            provider_id,
            &cfg.base_url,
            api_key
                .ok_or_else(|| LlmError::Config("anthropic provider requires an API key".into()))?,
            cfg.headers.clone(),
            timeout,
        )?),
        ProviderKind::OpenaiCompatible => Arc::new(openai::OpenAiCompatProvider::new(
            provider_id,
            &cfg.base_url,
            api_key,
            cfg.headers.clone(),
            timeout,
        )?),
    })
}

/// Add one finished request to the token usage log (`emily usage`). Best effort; a no-op until
/// the app has started the log.
pub fn log_usage(source: &str, model: &str, usage: &Usage) {
    emily_core::usage::record(
        source,
        model,
        usage.input_tokens,
        usage.cache_read_tokens,
        usage.output_tokens,
        usage.reasoning_tokens,
    );
}
