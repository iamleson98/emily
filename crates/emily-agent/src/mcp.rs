//! MCP (Model Context Protocol) client: remote tools exposed as local tools.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emily_core::config::{McpConfig, McpServerConfig};
use emily_llm::ToolSpec;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{Peer, RoleClient, ServiceExt};
use serde_json::{Value, json};

use crate::error::AgentError;
use crate::tools::{Tool, ToolContext, ToolRegistry, is_valid_tool_name};

/// Time allowed per server to connect and list its tools.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_NAME_LEN: usize = 64;

type Client = RunningService<RoleClient, ()>;

/// Keeps MCP client connections alive. Dropping it cancels every client; stdio servers are shut
/// down with their child processes.
#[must_use = "dropping the handles disconnects every MCP server"]
pub struct McpHandles {
    clients: Vec<(String, Client)>,
}

impl McpHandles {
    /// Names of the servers that connected.
    pub fn servers(&self) -> impl Iterator<Item = &str> {
        self.clients.iter().map(|(n, _)| n.as_str())
    }

    /// Whether no server connected.
    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// Disconnect all servers and wait for their tasks to finish.
    pub async fn shutdown(self) {
        for (name, client) in self.clients {
            if let Err(e) = client.cancel().await {
                tracing::debug!(server = %name, "mcp shutdown: {e}");
            }
        }
    }
}

/// Turn `<server>__<tool>` into a valid tool name: characters outside `[A-Za-z0-9_-]` become `_`,
/// and the result is truncated to 64 characters.
pub(crate) fn sanitize_tool_name(server: &str, tool: &str) -> String {
    format!("{server}__{tool}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(MAX_NAME_LEN)
        .collect()
}

/// A sanitized name that does not collide with `taken`, adding a numeric suffix if needed.
pub(crate) fn unique_tool_name(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_owned();
    }
    for n in 2.. {
        let suffix = format!("_{n}");
        let stem: String = base.chars().take(MAX_NAME_LEN - suffix.len()).collect();
        let candidate = format!("{stem}{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    unreachable!("an unused suffix always exists")
}

/// Flatten a tool result to text: text blocks joined by newlines, other blocks noted.
pub(crate) fn result_to_text(result: &CallToolResult) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in &result.content {
        match block.as_text() {
            Some(t) => parts.push(t.text.clone()),
            None => parts.push("[non-text content omitted]".into()),
        }
    }
    if parts.is_empty()
        && let Some(structured) = &result.structured_content
    {
        parts.push(structured.to_string());
    }
    parts.join("\n")
}

/// Make sure a server-provided schema is an object schema.
fn object_schema(schema: &serde_json::Map<String, Value>) -> Value {
    let mut schema = schema.clone();
    schema
        .entry("type")
        .or_insert_with(|| Value::String("object".into()));
    if !schema.contains_key("properties") {
        schema.insert("properties".into(), json!({}));
    }
    Value::Object(schema)
}

/// A remote MCP tool.
struct McpTool {
    peer: Peer<RoleClient>,
    remote_name: String,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for McpTool {
    fn egress(&self) -> bool {
        true
    }

    /// No target: any argument can carry private text, and a `url` or `query` among them says
    /// nothing about where the server sends it. After a private read this always asks.
    fn egress_target(&self, _input: &Value) -> Option<crate::tools::EgressTarget> {
        None
    }

    fn untrusted(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let args = match input {
            Value::Object(map) => Some(map),
            Value::Null => None,
            other => {
                return Err(AgentError::tool(format!(
                    "arguments must be an object, got {other}"
                )));
            }
        };
        let mut params = CallToolRequestParams::new(self.remote_name.clone());
        if let Some(args) = args {
            params = params.with_arguments(args);
        }
        let result = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(AgentError::Cancelled),
            r = self.peer.call_tool(params) => r.map_err(|e| AgentError::tool(format!("MCP call failed: {e}")))?,
        };
        let text = result_to_text(&result);
        if result.is_error == Some(true) {
            Err(AgentError::Tool(if text.is_empty() {
                "the tool reported an error".into()
            } else {
                text
            }))
        } else if text.is_empty() {
            Ok("(no output)".into())
        } else {
            Ok(text)
        }
    }
}

async fn connect(server: &McpServerConfig) -> Result<Client, String> {
    match (&server.command, &server.url) {
        (Some(command), None) => {
            let transport =
                TokioChildProcess::new(tokio::process::Command::new(command).configure(|cmd| {
                    cmd.args(&server.args);
                    cmd.envs(&server.env);
                }))
                .map_err(|e| format!("could not start `{command}`: {e}"))?;
            ().serve(transport).await.map_err(|e| e.to_string())
        }
        (None, Some(url)) => {
            let transport = StreamableHttpClientTransport::from_uri(url.as_str());
            ().serve(transport).await.map_err(|e| e.to_string())
        }
        _ => Err("needs exactly one of `command` or `url`".into()),
    }
}

async fn connect_and_list(
    server: &McpServerConfig,
) -> Result<(Client, Vec<rmcp::model::Tool>), String> {
    let client = connect(server).await?;
    let tools = client
        .list_all_tools()
        .await
        .map_err(|e| format!("could not list tools: {e}"))?;
    Ok((client, tools))
}

/// Connect all enabled servers; failures are logged and skipped (never fatal).
/// Each remote tool is registered as `<server>__<tool>` (sanitized, at most 64 characters).
pub async fn register_servers(cfg: &McpConfig, registry: &mut ToolRegistry) -> McpHandles {
    let enabled: Vec<&McpServerConfig> = cfg.servers.iter().filter(|s| s.enabled).collect();
    // Connect concurrently: each server has its own 10 s budget.
    let attempts = enabled.iter().map(|server| async move {
        let result = tokio::time::timeout(CONNECT_TIMEOUT, connect_and_list(server)).await;
        (*server, result)
    });
    let outcomes = futures::future::join_all(attempts).await;

    let mut clients = Vec::new();
    for (server, outcome) in outcomes {
        let (client, tools) = match outcome {
            Ok(Ok(ok)) => ok,
            Ok(Err(e)) => {
                tracing::warn!(server = %server.name, "MCP server skipped: {e}");
                continue;
            }
            Err(_) => {
                tracing::warn!(server = %server.name, "MCP server skipped: connect timed out");
                continue;
            }
        };
        let peer = client.peer().clone();
        let mut registered = 0usize;
        for tool in tools {
            let name = unique_tool_name(&sanitize_tool_name(&server.name, &tool.name), |n| {
                registry.contains(n)
            });
            if !is_valid_tool_name(&name) {
                tracing::warn!(server = %server.name, tool = %tool.name, "skipping MCP tool with unusable name");
                continue;
            }
            let description = tool
                .description
                .as_deref()
                .map(str::to_owned)
                .or_else(|| tool.title.clone())
                .unwrap_or_else(|| tool.name.to_string());
            registry.register(Arc::new(McpTool {
                peer: peer.clone(),
                remote_name: tool.name.to_string(),
                spec: ToolSpec {
                    name,
                    description,
                    input_schema: object_schema(&tool.input_schema),
                },
            }));
            registered += 1;
        }
        tracing::info!(server = %server.name, tools = registered, "MCP server connected");
        clients.push((server.name.clone(), client));
    }
    McpHandles { clients }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ContentBlock as Content;

    #[test]
    fn names_are_sanitized_and_truncated() {
        assert_eq!(
            sanitize_tool_name("github", "create_issue"),
            "github__create_issue"
        );
        assert_eq!(
            sanitize_tool_name("my-srv", "list files/now"),
            "my-srv__list_files_now"
        );
        assert_eq!(sanitize_tool_name("s", "naïve.tool"), "s__na_ve_tool");
        let long = sanitize_tool_name("server", &"x".repeat(100));
        assert_eq!(long.len(), 64);
        assert!(long.starts_with("server__x"));
        for name in [sanitize_tool_name("a b", "c.d"), long] {
            assert!(is_valid_tool_name(&name), "{name}");
        }
    }

    #[test]
    fn collisions_get_a_suffix_within_the_limit() {
        let base = "a".repeat(64);
        let taken = [base.clone()];
        let name = unique_tool_name(&base, |n| taken.iter().any(|t| t == n));
        assert_eq!(name.len(), 64);
        assert!(name.ends_with("_2"));
        assert_eq!(unique_tool_name("x", |_| false), "x");
        let taken = ["x".to_string(), "x_2".to_string()];
        assert_eq!(
            unique_tool_name("x", |n| taken.iter().any(|t| t == n)),
            "x_3"
        );
    }

    #[test]
    fn results_are_joined_as_text() {
        let r = CallToolResult::success(vec![Content::text("line one"), Content::text("line two")]);
        assert_eq!(result_to_text(&r), "line one\nline two");
        assert_eq!(result_to_text(&CallToolResult::success(vec![])), "");
    }

    #[test]
    fn error_flag_is_carried() {
        let r = CallToolResult::error(vec![Content::text("bad input")]);
        assert_eq!(r.is_error, Some(true));
        assert_eq!(result_to_text(&r), "bad input");
    }

    #[test]
    fn schemas_are_normalized_to_objects() {
        let empty = serde_json::Map::new();
        assert_eq!(
            object_schema(&empty),
            json!({"type": "object", "properties": {}})
        );
        let given =
            json!({"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]});
        assert_eq!(object_schema(given.as_object().unwrap()), given);
    }

    #[tokio::test]
    async fn unreachable_servers_are_skipped_without_failing() {
        let cfg = McpConfig {
            servers: vec![
                McpServerConfig {
                    name: "broken".into(),
                    command: Some("/definitely/not/a/binary".into()),
                    args: vec![],
                    env: Default::default(),
                    url: None,
                    enabled: true,
                },
                McpServerConfig {
                    name: "off".into(),
                    command: Some("/bin/true".into()),
                    args: vec![],
                    env: Default::default(),
                    url: None,
                    enabled: false,
                },
            ],
        };
        let mut registry = ToolRegistry::new();
        let handles = register_servers(&cfg, &mut registry).await;
        assert!(handles.is_empty());
        assert!(registry.is_empty());
    }
}
