//! `ask_expert`: the fast model consults the smart model for a spoken answer to a hard question.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emily_core::config::ProfileConfig;
use emily_llm::{
    ChatRequest, ContentPart, LlmError, LlmProvider, Message, Role, StreamEvent, ToolChoice,
    ToolSpec,
};
use futures::StreamExt;
use serde_json::{Value, json};

use super::{Tool, ToolContext, opt_str_field, str_field, truncate_with_note};
use crate::error::AgentError;

/// Tool name, also used by the agent loop to decide whether to snapshot the history.
pub(crate) const NAME: &str = "ask_expert";

/// Hard limit on one consultation.
const TIMEOUT: Duration = Duration::from_secs(90);
/// How many recent text messages of the conversation the expert sees.
pub const HISTORY_MESSAGES: usize = 8;
/// Raw history messages captured per snapshot. Larger than [`HISTORY_MESSAGES`] because tool
/// traffic is dropped when the request is built.
const SNAPSHOT_RAW_MESSAGES: usize = 32;
/// Per-message cap on conversation text handed to the expert.
const MAX_MESSAGE_CHARS: usize = 1500;
/// Cap on the question and context fields.
const MAX_INPUT_CHARS: usize = 6000;

/// System prompt of the expert.
pub const EXPERT_SYSTEM_PROMPT: &str = "You are the expert behind a voice assistant. Answer the \
question thoroughly but in spoken style: plain sentences, no markdown, lists or code, at most \
~120 words unless the question truly needs more; lead with the answer, include the key reasoning \
in a sentence or two.";

/// Appended to the expert's answer so the fast model relays it well.
const RELAY_NOTE: &str = "[Relay the expert's answer to the user naturally and briefly, in \
spoken style. Keep its conclusion and key reasoning; do not shrink it into a vague one-liner.]";

/// Consults the `smart` model; has no tools of its own.
pub struct AskExpert {
    provider: Arc<dyn LlmProvider>,
    model: String,
    max_tokens: u32,
    temperature: Option<f32>,
    reasoning_effort: Option<String>,
}

impl AskExpert {
    /// Build the tool from the `smart` profile.
    pub fn new(provider: Arc<dyn LlmProvider>, profile: &ProfileConfig) -> Self {
        Self {
            provider,
            model: profile.model.clone(),
            max_tokens: profile.max_tokens,
            temperature: profile.temperature,
            reasoning_effort: profile.reasoning_effort.clone(),
        }
    }
}

/// The tail of `history` worth snapshotting for [`ToolContext::recent_history`].
pub(crate) fn snapshot(history: &[Message]) -> Vec<Message> {
    let start = history.len().saturating_sub(SNAPSHOT_RAW_MESSAGES);
    history[start..].to_vec()
}

/// Reduce `history` to plain conversation: text parts only, empty messages dropped, the last
/// [`HISTORY_MESSAGES`] kept, consecutive same-role messages merged, and the result starting with
/// a user message (so roles alternate user, assistant, user, ...). May end with either role.
pub fn conversation_snapshot(history: &[Message]) -> Vec<Message> {
    let mut texts: Vec<(Role, String)> = history
        .iter()
        .filter_map(|m| {
            let text: String = m
                .content
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } if !text.trim().is_empty() => Some(text.trim()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some((m.role, text))
        })
        .collect();
    let skip = texts.len().saturating_sub(HISTORY_MESSAGES);
    texts.drain(..skip);

    let mut out: Vec<Message> = Vec::new();
    for (role, text) in texts {
        let text = truncate_with_note(text, MAX_MESSAGE_CHARS);
        match out.last_mut() {
            Some(last) if last.role == role => {
                last.content.push(ContentPart::Text { text });
            }
            None if role == Role::Assistant => {} // must start with the user
            _ => out.push(Message {
                role,
                content: vec![ContentPart::Text { text }],
            }),
        }
    }
    out
}

/// The full message list for the expert: the conversation snapshot followed by the question
/// (merged into the last message when that one is already from the user).
pub fn expert_messages(history: &[Message], question: &str, context: Option<&str>) -> Vec<Message> {
    let mut messages = conversation_snapshot(history);
    let mut ask = format!("Question: {question}");
    if let Some(context) = context {
        ask.push_str("\n\nContext: ");
        ask.push_str(context);
    }
    match messages.last_mut() {
        Some(last) if last.role == Role::User => {
            last.content.push(ContentPart::Text { text: ask });
        }
        _ => messages.push(Message::user_text(ask)),
    }
    messages
}

#[async_trait]
impl Tool for AskExpert {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.into(),
            description: "Consult a stronger model for a hard question that needs careful \
                          thinking and a spoken answer: multi-step reasoning, trade-offs, \
                          planning, debugging logic, non-trivial math, or advice where being \
                          wrong matters. Returns the expert's answer; relay it naturally and \
                          briefly. It sees the recent conversation, but make the question \
                          self-contained and put any needed facts in `context`. Do not use it \
                          for simple facts, chit-chat, or anything another tool can answer."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string", "description": "The complete, self-contained question."},
                    "context": {"type": "string", "description": "Optional facts, constraints or numbers the expert needs."}
                },
                "required": ["question"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Let me think about that properly. It may take a minute.".into())
    }

    fn timeout(&self) -> Duration {
        TIMEOUT
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let question =
            truncate_with_note(str_field(&input, "question")?.to_owned(), MAX_INPUT_CHARS);
        let context = opt_str_field(&input, "context")
            .map(|c| truncate_with_note(c.to_owned(), MAX_INPUT_CHARS));
        let request = ChatRequest {
            core_tools: 0,
            model: self.model.clone(),
            system: EXPERT_SYSTEM_PROMPT.to_owned(),
            messages: expert_messages(&ctx.recent_history, &question, context.as_deref()),
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            reasoning_effort: self.reasoning_effort.clone(),
        };
        let model = request.model.clone();
        let text = collect_text(self.provider.as_ref(), request, &model, &ctx.cancel).await?;
        let text = text.trim();
        if text.is_empty() {
            return Err(AgentError::tool("the expert returned no answer"));
        }
        Ok(format!("{text}\n\n{RELAY_NOTE}"))
    }
}

/// Stream a response and return its text, aborting promptly on cancellation.
async fn collect_text(
    provider: &dyn LlmProvider,
    request: ChatRequest,
    model: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, AgentError> {
    let mut stream = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AgentError::Cancelled),
        s = provider.stream(request) => s?,
    };
    let mut text = String::new();
    loop {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AgentError::Cancelled),
            e = stream.next() => e,
        };
        match event {
            None => {
                return Err(LlmError::Protocol(
                    "the model stream ended without a Done event".into(),
                )
                .into());
            }
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(StreamEvent::TextDelta(delta))) => text.push_str(&delta),
            Some(Ok(StreamEvent::Done { usage, .. })) => {
                emily_llm::log_usage("ask_expert", model, &usage);
                return Ok(text);
            }
            Some(Ok(_)) => {} // reasoning and (unexpected) tool calls are ignored
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Reply, ScriptedProvider, TempDir, test_ctx};
    use emily_llm::{StopReason, Usage};

    fn done() -> StreamEvent {
        StreamEvent::Done {
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }
    }

    fn profile() -> ProfileConfig {
        emily_core::Config::default().llm.profiles["smart"].clone()
    }

    fn tool_use(id: &str) -> ContentPart {
        ContentPart::ToolUse {
            id: id.into(),
            name: "weather".into(),
            input: json!({}),
        }
    }

    fn tool_result(id: &str) -> ContentPart {
        ContentPart::ToolResult {
            tool_use_id: id.into(),
            content: "sunny".into(),
            is_error: false,
        }
    }

    fn roles(messages: &[Message]) -> Vec<Role> {
        messages.iter().map(|m| m.role).collect()
    }

    fn assert_valid(messages: &[Message]) {
        assert_eq!(messages.first().map(|m| m.role), Some(Role::User));
        for pair in messages.windows(2) {
            assert_ne!(pair[0].role, pair[1].role, "roles must alternate");
        }
        for m in messages {
            assert!(
                m.content
                    .iter()
                    .all(|p| matches!(p, ContentPart::Text { .. }))
            );
            assert!(!m.text().trim().is_empty());
        }
    }

    #[test]
    fn snapshot_strips_tool_and_thinking_parts_and_keeps_alternation() {
        let history = vec![
            Message::user_text("what is the weather"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentPart::Thinking {
                        text: "hmm".into(),
                        signature: None,
                    },
                    ContentPart::Text {
                        text: "Checking.".into(),
                    },
                    tool_use("a"),
                ],
            },
            Message {
                role: Role::User,
                content: vec![tool_result("a")],
            },
            Message::assistant_text("Sunny and warm."),
            Message::user_text("should I bike?"),
        ];
        let snap = conversation_snapshot(&history);
        assert_valid(&snap);
        // The tool-result-only user message vanishes and the two assistant messages merge.
        assert_eq!(roles(&snap), [Role::User, Role::Assistant, Role::User]);
        assert_eq!(snap[1].text(), "Checking.Sunny and warm.");
        assert!(!snap[1].text().contains("hmm"));
    }

    #[test]
    fn snapshot_drops_leading_assistant_and_empty_messages() {
        let history = vec![
            Message::assistant_text("orphan reply"),
            Message {
                role: Role::User,
                content: vec![tool_result("x")],
            },
            Message::assistant_text("   "),
            Message::user_text("hello"),
        ];
        let snap = conversation_snapshot(&history);
        assert_valid(&snap);
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].text(), "hello");
        assert!(conversation_snapshot(&[]).is_empty());
        assert!(conversation_snapshot(&[Message::assistant_text("only me")]).is_empty());
    }

    #[test]
    fn snapshot_keeps_only_the_recent_messages_and_truncates_long_ones() {
        let mut history = Vec::new();
        for i in 0..20 {
            history.push(Message::user_text(format!("question {i}")));
            history.push(Message::assistant_text(format!("answer {i}")));
        }
        history.push(Message::user_text("x".repeat(MAX_MESSAGE_CHARS * 3)));
        let snap = conversation_snapshot(&history);
        assert_valid(&snap);
        // The last 8 messages start with an assistant one, which is dropped to start with a user.
        assert_eq!(snap.len(), HISTORY_MESSAGES - 1);
        let all: String = snap.iter().map(Message::text).collect();
        assert!(!all.contains("question 0"));
        assert!(!all.contains("answer 16"));
        assert!(all.contains("answer 19"));
        let last = snap.last().unwrap().text();
        assert!(last.ends_with("[truncated]"));
        assert!(last.chars().count() < MAX_MESSAGE_CHARS + 20);
    }

    #[test]
    fn snapshot_keeps_the_user_start_when_the_cut_lands_on_an_assistant() {
        let mut history = Vec::new();
        for i in 0..6 {
            history.push(Message::user_text(format!("u{i}")));
            history.push(Message::assistant_text(format!("a{i}")));
        }
        // 12 messages -> last 8 = u2 a2 ... a5: starts with a user message already.
        let snap = conversation_snapshot(&history);
        assert_valid(&snap);
        assert_eq!(snap[0].text(), "u2");
        // Odd cut: 7 messages kept after dropping one: begins with an assistant, which is dropped.
        history.push(Message::user_text("u6"));
        let snap = conversation_snapshot(&history);
        assert_valid(&snap);
        assert_eq!(snap[0].text(), "u3");
    }

    #[test]
    fn question_merges_into_a_trailing_user_message() {
        let history = vec![
            Message::user_text("hi"),
            Message::assistant_text("hello"),
            Message::user_text("compare A and B"),
        ];
        let msgs = expert_messages(&history, "A or B?", Some("budget is 5"));
        assert_valid(&msgs);
        assert_eq!(roles(&msgs), [Role::User, Role::Assistant, Role::User]);
        let last = msgs.last().unwrap().text();
        assert!(last.contains("compare A and B"));
        assert!(last.contains("Question: A or B?"));
        assert!(last.contains("Context: budget is 5"));

        // Trailing assistant: the question becomes its own user message.
        let history = vec![Message::user_text("hi"), Message::assistant_text("hello")];
        let msgs = expert_messages(&history, "why?", None);
        assert_valid(&msgs);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2].text(), "Question: why?");

        // No history at all.
        let msgs = expert_messages(&[], "why?", None);
        assert_valid(&msgs);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn agent_snapshot_is_bounded() {
        let history: Vec<_> = (0..100)
            .map(|i| Message::user_text(i.to_string()))
            .collect();
        let snap = snapshot(&history);
        assert_eq!(snap.len(), SNAPSHOT_RAW_MESSAGES);
        assert_eq!(snap.last().unwrap().text(), "99");
        assert_eq!(snapshot(&history[..3]).len(), 3);
    }

    #[tokio::test]
    async fn calls_the_smart_model_with_history_and_no_tools() {
        let provider = ScriptedProvider::sequence(vec![Reply::ok(vec![
            StreamEvent::Thinking {
                text: "pondering".into(),
                signature: None,
            },
            StreamEvent::TextDelta("Pick B. ".into()),
            StreamEvent::TextDelta("It is cheaper.".into()),
            done(),
        ])]);
        let tool = AskExpert::new(provider.clone(), &profile());
        let tmp = TempDir::new("expert");
        let mut ctx = test_ctx(&tmp.path().join("ws"));
        ctx.recent_history = Arc::new(vec![
            Message::user_text("I'm choosing between A and B"),
            Message {
                role: Role::Assistant,
                content: vec![tool_use("t1")],
            },
            Message {
                role: Role::User,
                content: vec![tool_result("t1")],
            },
        ]);
        let out = tool
            .call(
                json!({"question": "A or B?", "context": "budget is 5"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.starts_with("Pick B. It is cheaper."));
        assert!(out.contains("Relay the expert's answer"));
        assert!(!out.contains("pondering"));

        let reqs = provider.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].model, profile().model);
        assert_eq!(reqs[0].system, EXPERT_SYSTEM_PROMPT);
        assert!(reqs[0].tools.is_empty());
        assert_valid(&reqs[0].messages);
        assert_eq!(reqs[0].messages.len(), 1);
        let text = reqs[0].messages[0].text();
        assert!(text.contains("choosing between A and B"));
        assert!(text.contains("Question: A or B?"));
        assert!(text.contains("budget is 5"));

        assert_eq!(
            tool.spoken_hint(&json!({})).as_deref(),
            Some("Let me think about that properly. It may take a minute.")
        );
        assert_eq!(tool.timeout(), Duration::from_secs(90));
        assert!(!tool.sensitive());
        assert!(!tool.untrusted());
    }

    #[tokio::test]
    async fn rejects_bad_input_and_empty_answers() {
        let tmp = TempDir::new("expert2");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let provider = ScriptedProvider::sequence(vec![Reply::ok(vec![done()])]);
        let tool = AskExpert::new(provider, &profile());
        assert!(tool.call(json!({}), &ctx).await.is_err());
        assert!(tool.call(json!({"question": "  "}), &ctx).await.is_err());
        let err = tool
            .call(json!({"question": "why?"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no answer"));
    }

    #[tokio::test]
    async fn cancellation_is_prompt() {
        let tmp = TempDir::new("expert3");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let provider =
            ScriptedProvider::sequence(vec![Reply::hanging(vec![StreamEvent::TextDelta(
                "partial".into(),
            )])]);
        let tool = AskExpert::new(provider, &profile());
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.cancel();
        });
        assert!(matches!(
            tool.call(json!({"question": "why?"}), &ctx).await,
            Err(AgentError::Cancelled)
        ));
    }
}
