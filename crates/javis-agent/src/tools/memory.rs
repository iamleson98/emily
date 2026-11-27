//! Memory tools: `remember`, `recall`, `forget`.

use std::sync::Arc;

use async_trait::async_trait;
use javis_llm::ToolSpec;
use javis_memory::{ConversationLog, Memory, MemoryDraft, MemoryKind, MemoryStore, TurnRecord};
use serde_json::{Value, json};

use super::{Tool, ToolContext, str_field};
use crate::error::AgentError;

const RECALL_MEMORIES: usize = 5;
const RECALL_TURNS: usize = 3;
const CONTENT_CHARS: usize = 300;

/// Build the memory tools that the available backends support. `remember` and `forget` need a
/// [`MemoryStore`]; `recall` works with a store, a log, or both.
pub fn memory_tools(
    store: Option<Arc<MemoryStore>>,
    log: Option<Arc<ConversationLog>>,
) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    if let Some(store) = &store {
        tools.push(Arc::new(Remember {
            store: Arc::clone(store),
        }));
    }
    tools.push(Arc::new(Recall {
        store: store.clone(),
        log,
    }));
    if let Some(store) = store {
        tools.push(Arc::new(Forget { store }));
    }
    tools
}

fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

fn memory_line(m: &Memory) -> String {
    format!(
        "- [{}] ({}) {}: {}",
        m.id,
        m.kind.as_str(),
        m.title,
        clip(&m.content, CONTENT_CHARS)
    )
}

fn turn_line(t: &TurnRecord) -> String {
    format!(
        "- {}: user said \"{}\"; you answered \"{}\"",
        t.at.format("%Y-%m-%d"),
        clip(&t.user, 200),
        clip(&t.assistant, 200)
    )
}

/// Saves a durable fact about the user.
pub struct Remember {
    store: Arc<MemoryStore>,
}

#[async_trait]
impl Tool for Remember {
    fn sensitive(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "remember".into(),
            description: "Save a lasting fact or preference about the user, their work or people \
                          in their life, or something they explicitly ask you to remember. Not \
                          for one-off questions, things you can look up, or secrets (passwords, \
                          keys, card numbers). Saving a memory with an existing title updates it. \
                          Afterwards confirm in a few words."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "Short title, e.g. \"Prefers metric units\"."},
                    "content": {"type": "string", "description": "The fact, one or two sentences."},
                    "kind": {
                        "type": "string",
                        "enum": ["profile", "preference", "fact", "project", "episode"],
                        "description": "profile = who they are; preference = how they like things; fact = durable fact; project = ongoing work; episode = notable event. Default fact."
                    },
                    "pinned": {"type": "boolean", "description": "Always include in context. Only for essentials. Default false."}
                },
                "required": ["title", "content"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let title = str_field(&input, "title")?.to_owned();
        let content = str_field(&input, "content")?.to_owned();
        let kind = match input.get("kind").and_then(Value::as_str) {
            None => MemoryKind::Fact,
            Some(k) => MemoryKind::parse(k)
                .ok_or_else(|| AgentError::tool(format!("unknown kind `{k}`")))?,
        };
        let pinned = input
            .get("pinned")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let store = Arc::clone(&self.store);
        let saved = tokio::task::spawn_blocking(move || {
            store.upsert(MemoryDraft {
                id: None,
                title,
                kind,
                content,
                pinned,
            })
        })
        .await
        .map_err(|e| AgentError::tool(format!("memory save failed: {e}")))??;
        Ok(format!("Saved memory [{}]: {}", saved.id, saved.title))
    }
}

/// Searches memories and past conversations.
pub struct Recall {
    store: Option<Arc<MemoryStore>>,
    log: Option<Arc<ConversationLog>>,
}

#[async_trait]
impl Tool for Recall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "recall".into(),
            description:
                "Search long-term memory and past conversations. Use when the user refers \
                          to something from earlier that is not in the context, or asks \"what did \
                          I tell you about…\"."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Keywords to search for."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let query = str_field(&input, "query")?.to_owned();
        let (store, log) = (self.store.clone(), self.log.clone());
        tokio::task::spawn_blocking(move || {
            let memories: Vec<Memory> = store
                .map(|s| {
                    s.search(&query, RECALL_MEMORIES)
                        .into_iter()
                        .map(|(m, _)| m)
                        .collect()
                })
                .unwrap_or_default();
            let turns = match log {
                Some(l) => l.search(&query, RECALL_TURNS)?,
                None => Vec::new(),
            };
            Ok::<_, AgentError>(format_recall(&memories, &turns))
        })
        .await
        .map_err(|e| AgentError::tool(format!("recall failed: {e}")))?
    }
}

fn format_recall(memories: &[Memory], turns: &[TurnRecord]) -> String {
    if memories.is_empty() && turns.is_empty() {
        return "Nothing found.".into();
    }
    let mut out = String::new();
    if !memories.is_empty() {
        out.push_str("Memories:\n");
        out.push_str(
            &memories
                .iter()
                .map(memory_line)
                .collect::<Vec<_>>()
                .join("\n"),
        );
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

/// Deletes a memory by id.
pub struct Forget {
    store: Arc<MemoryStore>,
}

#[async_trait]
impl Tool for Forget {
    fn sensitive(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "forget".into(),
            description: "Delete a memory by its id (shown in square brackets in the memory list \
                          or in recall results). Use when the user asks you to forget something or \
                          a memory is wrong. Confirm with the user before deleting."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Memory id, e.g. \"prefers-metric-units\"."}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let id = str_field(&input, "id")?.trim_matches(['[', ']']).to_owned();
        let store = Arc::clone(&self.store);
        let removed = {
            let id = id.clone();
            tokio::task::spawn_blocking(move || store.delete(&id))
                .await
                .map_err(|e| AgentError::tool(format!("forget failed: {e}")))??
        };
        if removed {
            Ok(format!("Forgot memory [{id}]"))
        } else {
            Err(AgentError::tool(format!("no memory with id `{id}`")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};

    fn setup() -> (TempDir, Arc<MemoryStore>, Arc<ConversationLog>) {
        let tmp = TempDir::new("memtools");
        let store = Arc::new(MemoryStore::open(&tmp.path().join("memory")).unwrap());
        let log = Arc::new(ConversationLog::open(&tmp.path().join("conversations.jsonl")).unwrap());
        (tmp, store, log)
    }

    #[test]
    fn tool_set_depends_on_backends() {
        let (_t, store, log) = setup();
        let names = |tools: Vec<Arc<dyn Tool>>| -> Vec<String> {
            tools.iter().map(|t| t.spec().name).collect()
        };
        assert_eq!(
            names(memory_tools(Some(store.clone()), Some(log.clone()))),
            ["remember", "recall", "forget"]
        );
        assert_eq!(names(memory_tools(None, Some(log))), ["recall"]);
    }

    #[tokio::test]
    async fn remember_recall_forget_roundtrip() {
        let (tmp, store, log) = setup();
        let ctx = test_ctx(tmp.path());
        let tools = memory_tools(Some(store.clone()), Some(log.clone()));
        let (remember, recall, forget) = (&tools[0], &tools[1], &tools[2]);

        let out = remember
            .call(json!({"title": "Lives in Hanoi", "content": "The user lives in Hanoi, Vietnam.", "kind": "profile"}), &ctx)
            .await
            .unwrap();
        assert_eq!(out, "Saved memory [lives-in-hanoi]: Lives in Hanoi");
        assert_eq!(
            store.get("lives-in-hanoi").unwrap().kind,
            MemoryKind::Profile
        );

        log.append(&TurnRecord {
            session_id: "s".into(),
            at: chrono::Utc::now(),
            user: "Plan a trip to Da Nang".into(),
            assistant: "Sure, three days is good for Da Nang.".into(),
        })
        .unwrap();

        let found = recall.call(json!({"query": "Hanoi"}), &ctx).await.unwrap();
        assert!(found.contains("Memories:\n- [lives-in-hanoi] (profile) Lives in Hanoi"));
        let found = recall
            .call(json!({"query": "Da Nang trip"}), &ctx)
            .await
            .unwrap();
        assert!(found.contains("Past conversations:") && found.contains("three days"));
        assert_eq!(
            recall.call(json!({"query": "zzzzqq"}), &ctx).await.unwrap(),
            "Nothing found."
        );

        assert_eq!(
            forget
                .call(json!({"id": "lives-in-hanoi"}), &ctx)
                .await
                .unwrap(),
            "Forgot memory [lives-in-hanoi]"
        );
        assert!(
            forget
                .call(json!({"id": "lives-in-hanoi"}), &ctx)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn remember_rejects_secrets_and_bad_input() {
        let (tmp, store, _log) = setup();
        let ctx = test_ctx(tmp.path());
        let remember = Remember { store };
        let err = remember
            .call(json!({"title": "Key", "content": "my key is sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("secret"), "{err}");
        assert!(remember.call(json!({"title": "x"}), &ctx).await.is_err());
        assert!(
            remember
                .call(json!({"title": "x", "content": "y", "kind": "bogus"}), &ctx)
                .await
                .is_err()
        );
    }
}
