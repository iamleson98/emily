//! Provider-neutral chat types. Provider clients translate these to and from their wire format.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Conversation role. System instructions live in [`ChatRequest::system`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The human (and tool results, which are sent back on the user side).
    User,
    /// The model.
    Assistant,
}

/// One piece of message content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    /// Plain text.
    Text {
        /// The text.
        text: String,
    },
    /// Model reasoning (assistant messages only). Never spoken or shown as an answer, but must be
    /// echoed back verbatim in later requests: DeepSeek requires `reasoning_content` on assistant
    /// messages when tools are present, and Anthropic requires signed thinking blocks before
    /// tool_use blocks in tool loops.
    Thinking {
        /// Reasoning text.
        text: String,
        /// Anthropic thinking-block signature; `None` for OpenAI-compatible providers.
        signature: Option<String>,
    },
    /// The model asked to call a tool (assistant messages only).
    ToolUse {
        /// Provider-assigned call id; echoed back in the matching [`ContentPart::ToolResult`].
        id: String,
        /// Tool name.
        name: String,
        /// Arguments object.
        input: Value,
    },
    /// Result of a tool call (user messages only).
    ToolResult {
        /// Id of the [`ContentPart::ToolUse`] this answers.
        tool_use_id: String,
        /// Result text (JSON-encoded if structured).
        content: String,
        /// True when the tool failed; `content` then holds the error message.
        is_error: bool,
    },
}

/// A chat message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Author.
    pub role: Role,
    /// Ordered content parts.
    pub content: Vec<ContentPart>,
}

impl Message {
    /// A user message with a single text part.
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }

    /// An assistant message with a single text part.
    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }

    /// Concatenated text parts.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Name matching `^[a-zA-Z0-9_-]{1,64}$`.
    pub name: String,
    /// What it does and when to use it.
    pub description: String,
    /// JSON Schema (type "object") for the arguments.
    pub input_schema: Value,
}

/// Whether the model may call tools in this request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolChoice {
    /// The model decides.
    #[default]
    Auto,
    /// Tools stay defined (required by Anthropic when history holds tool_use blocks) but the
    /// model must answer in text. Used for the final round of a tool loop.
    None,
}

/// A request to a model.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    /// Model id as the provider names it.
    pub model: String,
    /// System prompt.
    pub system: String,
    /// Conversation so far; must start with a user message and alternate roles.
    pub messages: Vec<Message>,
    /// Tools offered to the model (may be empty).
    pub tools: Vec<ToolSpec>,
    /// How many of the first `tools` are the stable core (the rest were appended later, such as
    /// a loaded tool pack). The Anthropic client puts a cache breakpoint after the core, so the
    /// core stays cached when the tail changes. 0, or `tools.len()` and more: no tail.
    pub core_tools: usize,
    /// Whether the model may call `tools`.
    pub tool_choice: ToolChoice,
    /// Output token cap.
    pub max_tokens: u32,
    /// Sampling temperature; `None` = provider default.
    pub temperature: Option<f32>,
    /// Reasoning effort (`none`, `low`, `high`, `max`); `None` = provider default. Sent by the
    /// OpenAI-compatible client only; ignored by the Anthropic client.
    pub reasoning_effort: Option<String>,
}

/// Why the model stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Natural end of turn.
    EndTurn,
    /// Wants tool results before continuing.
    ToolUse,
    /// Hit `max_tokens`.
    MaxTokens,
    /// Hit a stop sequence.
    StopSequence,
    /// Refused / filtered.
    Refusal,
    /// Anything else the provider reported.
    Other,
}

/// Token accounting, when the provider reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt tokens (including cached).
    pub input_tokens: u32,
    /// Completion tokens.
    pub output_tokens: u32,
    /// Prompt tokens served from cache.
    pub cache_read_tokens: u32,
    /// Of `output_tokens`, those spent on reasoning, when the provider reports it
    /// (`completion_tokens_details.reasoning_tokens`).
    pub reasoning_tokens: u32,
}

/// One event from a streaming response.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A fragment of assistant text, in order.
    TextDelta(String),
    /// A complete reasoning block (emitted when the block ends; not streamed to speech).
    Thinking {
        /// Reasoning text.
        text: String,
        /// Anthropic signature, if any.
        signature: Option<String>,
    },
    /// The model began a tool call: its name is known, the arguments are still streaming. Only
    /// a hint for early reactions (a spoken "Checking the weather."); the complete
    /// [`StreamEvent::ToolCall`] always follows. Providers that cannot tell early never send it.
    ToolStart {
        /// Call id (may be empty when the provider sends it later).
        id: String,
        /// Tool name.
        name: String,
    },
    /// A complete tool call. Emitted once its arguments are fully received and parsed.
    ToolCall {
        /// Call id.
        id: String,
        /// Tool name.
        name: String,
        /// Parsed arguments (an object; `{}` if the model sent none).
        input: Value,
    },
    /// The response finished. Always the last event of a successful stream.
    Done {
        /// Why it stopped.
        stop_reason: StopReason,
        /// Token usage.
        usage: Usage,
    },
}
