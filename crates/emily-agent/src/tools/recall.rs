//! The `recall` tool: the fast model's deliberate "search your memory" call.
//!
//! Backed by the store's hybrid retrieval (FTS5 BM25, plus embeddings when an embedder is
//! loaded). Results carry dates so the model can answer "when" questions, episodes (summaries of
//! earlier conversations) are ranked up when `about_past` is set or the query reads like a
//! question about the past, and every returned memory is recorded as used. Read-only and cheap;
//! content is clipped, so one call stays small.

use std::sync::Arc;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use emily_memory::{ConversationLog, Hit, MemoryKind, MemoryStore, RecallOptions, TurnRecord};
use serde_json::{Value, json};

use super::{Tool, ToolContext, str_field};
use crate::error::AgentError;

const RECALL_MEMORIES: usize = 5;
const RECALL_TURNS: usize = 3;
const CONTENT_CHARS: usize = 300;

fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

/// One result line: `- [id] (kind) title: content`, with the date of an episode inside the
/// parentheses and the last-updated date of anything else after the content.
fn hit_line(h: &Hit) -> String {
    let m = &h.memory;
    let content = clip(&m.content, CONTENT_CHARS);
    if m.kind == MemoryKind::Episode {
        format!(
            "- [{}] (episode, {}) {}: {}",
            m.id,
            m.created.format("%Y-%m-%d"),
            m.title,
            content
        )
    } else {
        format!(
            "- [{}] ({}) {}: {} [updated {}]",
            m.id,
            m.kind.as_str(),
            m.title,
            content,
            m.updated.format("%Y-%m-%d")
        )
    }
}

fn turn_line(t: &TurnRecord) -> String {
    format!(
        "- {}: user said \"{}\"; you answered \"{}\"",
        t.at.format("%Y-%m-%d"),
        clip(&t.user, 200),
        clip(&t.assistant, 200)
    )
}

/// Searches memories (facts and episodes) and past conversation turns.
pub struct Recall {
    store: Option<Arc<MemoryStore>>,
    log: Option<Arc<ConversationLog>>,
}

impl Recall {
    /// A recall tool over whichever backends exist.
    pub fn new(store: Option<Arc<MemoryStore>>, log: Option<Arc<ConversationLog>>) -> Self {
        Self { store, log }
    }
}

#[async_trait]
impl Tool for Recall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "recall".into(),
            description: "Search your long-term memory on purpose: facts about the user and \
                          short summaries of earlier conversations, with dates. Only essential \
                          memories are listed in <memory>; use this when the user refers to \
                          something not there, asks \"what did I tell you about…\" or \"what did \
                          we talk about…\", or you need a detail you may have saved. Set \
                          about_past for questions about earlier conversations (\"last week\", \
                          \"last time\")."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "What to look for, as keywords or a short question."},
                    "about_past": {"type": "boolean", "description": "True when asking about earlier conversations or when something happened. Default false."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let query = str_field(&input, "query")?.to_owned();
        let about_past = input.get("about_past").and_then(Value::as_bool);
        let (store, log) = (self.store.clone(), self.log.clone());
        tokio::task::spawn_blocking(move || {
            let hits = match &store {
                Some(s) => {
                    // Pick up files edited by hand since the session started.
                    if let Err(e) = s.refresh() {
                        tracing::warn!("memory refresh failed: {e}");
                    }
                    let hits = s.recall(
                        &query,
                        &RecallOptions {
                            limit: RECALL_MEMORIES,
                            about_past,
                        },
                    );
                    let ids: Vec<String> = hits.iter().map(|h| h.memory.id.clone()).collect();
                    s.touch(&ids);
                    hits
                }
                None => Vec::new(),
            };
            let turns = match log {
                Some(l) => l.search(&query, RECALL_TURNS)?,
                None => Vec::new(),
            };
            Ok::<_, AgentError>(format_recall(&hits, &turns))
        })
        .await
        .map_err(|e| AgentError::tool(format!("recall failed: {e}")))?
    }
}

fn format_recall(hits: &[Hit], turns: &[TurnRecord]) -> String {
    if hits.is_empty() && turns.is_empty() {
        return "Nothing found.".into();
    }
    let mut out = String::new();
    if !hits.is_empty() {
        out.push_str("Memories:\n");
        out.push_str(&hits.iter().map(hit_line).collect::<Vec<_>>().join("\n"));
    }
    if !turns.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str("Past conversations:\n");
        out.push_str(&turns.iter().map(turn_line).collect::<Vec<_>>().join("\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};
    use emily_memory::{MemoryDraft, MemoryKind};

    fn put(store: &MemoryStore, title: &str, kind: MemoryKind, content: &str) {
        store
            .upsert(MemoryDraft {
                id: None,
                title: title.into(),
                kind,
                content: content.into(),
                pinned: false,
            })
            .unwrap();
    }

    #[tokio::test]
    async fn recall_returns_dated_facts_and_episodes() {
        let tmp = TempDir::new("recall");
        let store = Arc::new(MemoryStore::open(&tmp.path().join("memory")).unwrap());
        put(
            &store,
            "Dog named Biscuit",
            MemoryKind::Fact,
            "Golden retriever.",
        );
        put(
            &store,
            "Planned Hanoi trip",
            MemoryKind::Episode,
            "Discussed a trip to Hanoi by train.",
        );
        let tool = Recall::new(Some(store.clone()), None);
        let ctx = test_ctx(tmp.path());

        let out = tool.call(json!({"query": "dog"}), &ctx).await.unwrap();
        assert!(
            out.starts_with("Memories:\n- [dog-named-biscuit] (fact) Dog named Biscuit:"),
            "{out}"
        );
        assert!(out.contains("[updated 20"));
        assert_eq!(store.get("dog-named-biscuit").unwrap().life.use_count, 1);

        let out = tool
            .call(
                json!({"query": "what did we talk about last week", "about_past": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            out.contains("(episode, 20") && out.contains("Planned Hanoi trip"),
            "{out}"
        );
        assert_eq!(
            tool.call(json!({"query": "zzzzqq"}), &ctx).await.unwrap(),
            "Nothing found."
        );
        assert!(tool.call(json!({}), &ctx).await.is_err());
        let spec = tool.spec();
        assert!(!tool.sensitive() && !tool.untrusted());
        assert!(spec.input_schema["properties"]["about_past"].is_object());
    }
}
