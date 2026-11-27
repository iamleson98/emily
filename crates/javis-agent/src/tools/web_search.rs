//! `web_search`: web search through Tavily or Brave.

use std::time::Duration;

use async_trait::async_trait;
use javis_core::config::SearchProvider;
use javis_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext, http_error, or_cancelled, str_field, truncate_result};
use crate::error::AgentError;

const TAVILY_URL: &str = "https://api.tavily.com/search";
const BRAVE_URL: &str = "https://api.search.brave.com/res/v1/web/search";
const MAX_RESULTS: usize = 5;
const SNIPPET_CHARS: usize = 300;

/// Web search tool backed by the configured provider.
pub struct WebSearch {
    provider: SearchProvider,
}

impl WebSearch {
    /// Create the tool for `provider` (must not be [`SearchProvider::None`]).
    pub fn new(provider: SearchProvider) -> Self {
        Self { provider }
    }

    fn key_id(&self) -> &'static str {
        match self.provider {
            SearchProvider::Brave => "brave",
            _ => "tavily",
        }
    }
}

/// One search result.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn snippet(s: &str) -> String {
    let flat = strip_tags(s)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match flat.char_indices().nth(SNIPPET_CHARS) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Parse a Tavily response into `(answer, results)`.
pub(crate) fn parse_tavily(body: &Value) -> (Option<String>, Vec<SearchResult>) {
    let answer = body
        .get("answer")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_owned);
    let results = body
        .get("results")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .take(MAX_RESULTS)
                .map(|r| SearchResult {
                    title: strip_tags(&str_of(r, "title")),
                    url: str_of(r, "url"),
                    snippet: snippet(&str_of(r, "content")),
                })
                .collect()
        })
        .unwrap_or_default();
    (answer, results)
}

/// Parse a Brave web-search response into results.
pub(crate) fn parse_brave(body: &Value) -> Vec<SearchResult> {
    body.pointer("/web/results")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .take(MAX_RESULTS)
                .map(|r| SearchResult {
                    title: strip_tags(&str_of(r, "title")),
                    url: str_of(r, "url"),
                    snippet: snippet(&str_of(r, "description")),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Render the answer and results as text for the model.
pub(crate) fn format_results(answer: Option<&str>, results: &[SearchResult]) -> String {
    let mut out = String::new();
    if let Some(a) = answer {
        out.push_str(&format!("Answer: {a}\n\n"));
    }
    if results.is_empty() {
        out.push_str("No results.");
    }
    for (i, r) in results.iter().enumerate() {
        out.push_str(&format!(
            "{}. {}\n   {}\n   {}\n",
            i + 1,
            r.title,
            r.url,
            r.snippet
        ));
    }
    out.trim_end().to_owned()
}

fn status_error(provider: &str, status: reqwest::StatusCode) -> AgentError {
    match status.as_u16() {
        401 | 403 => AgentError::tool(format!(
            "{provider} rejected the API key; the user can fix it with `javis keys set {provider}`"
        )),
        429 => AgentError::tool(format!("{provider} rate limit reached; try again later")),
        s => AgentError::tool(format!("{provider} search failed with HTTP {s}")),
    }
}

impl WebSearch {
    async fn search(&self, query: &str, ctx: &ToolContext) -> Result<String, AgentError> {
        let key_id = self.key_id();
        let key = tokio::task::spawn_blocking(move || javis_core::secrets::resolve(key_id, None))
            .await
            .map_err(|e| AgentError::tool(format!("key lookup failed: {e}")))??;
        let timeout = Duration::from_secs(15);
        let resp = match self.provider {
            SearchProvider::Brave => {
                let url = format!(
                    "{BRAVE_URL}?q={}&count={MAX_RESULTS}",
                    urlencoding::encode(query)
                );
                ctx.http
                    .get(url)
                    .header("X-Subscription-Token", key)
                    .header(reqwest::header::ACCEPT, "application/json")
                    .timeout(timeout)
                    .send()
                    .await
            }
            _ => {
                ctx.http
                    .post(TAVILY_URL)
                    .bearer_auth(key)
                    .timeout(timeout)
                    .json(&json!({
                        "query": query,
                        "include_answer": true,
                        "max_results": MAX_RESULTS,
                        "search_depth": "basic"
                    }))
                    .send()
                    .await
            }
        }
        .map_err(|e| http_error("web search", e))?;
        if !resp.status().is_success() {
            return Err(status_error(key_id, resp.status()));
        }
        let body: Value = resp.json().await.map_err(|e| http_error("web search", e))?;
        let text = match self.provider {
            SearchProvider::Brave => format_results(None, &parse_brave(&body)),
            _ => {
                let (answer, results) = parse_tavily(&body);
                format_results(answer.as_deref(), &results)
            }
        };
        Ok(truncate_result(text))
    }
}

#[async_trait]
impl Tool for WebSearch {
    fn untrusted(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_search".into(),
            description: "Search the web and return a short answer plus the top results (title, \
                          URL, snippet). Use for news, recent events and facts you cannot answer \
                          confidently from memory. Follow up with fetch_url only when the \
                          snippets are not enough."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "A focused search query."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Searching the web.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let query = str_field(&input, "query")?.to_owned();
        or_cancelled(&ctx.cancel, self.search(&query, ctx)).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAVILY: &str = r#"{"query":"rust 2024 edition","answer":"The Rust 2024 edition shipped with Rust 1.85.",
        "results":[
        {"title":"Announcing Rust 1.85.0 and Rust 2024","url":"https://blog.rust-lang.org/2025/02/20/Rust-1.85.0.html",
         "content":"The Rust team is happy to announce a new version of Rust, 1.85.0.   This stabilizes the 2024 edition.","score":0.93},
        {"title":"Edition Guide","url":"https://doc.rust-lang.org/edition-guide/","content":"","score":0.5}],
        "response_time":1.2}"#;

    const BRAVE: &str = r#"{"type":"search","web":{"results":[
        {"title":"Rust <strong>2024</strong> Edition","url":"https://doc.rust-lang.org/edition-guide/rust-2024/",
         "description":"What&#x27;s new in the <strong>2024</strong> edition &amp; how to migrate."}]}}"#;

    #[test]
    fn tavily_parsing_and_format() {
        let (answer, results) = parse_tavily(&serde_json::from_str(TAVILY).unwrap());
        assert_eq!(
            answer.as_deref(),
            Some("The Rust 2024 edition shipped with Rust 1.85.")
        );
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0].snippet,
            "The Rust team is happy to announce a new version of Rust, 1.85.0. This stabilizes the 2024 edition."
        );
        let text = format_results(answer.as_deref(), &results);
        assert!(text.starts_with("Answer: The Rust 2024 edition"));
        assert!(
            text.contains("1. Announcing Rust 1.85.0 and Rust 2024\n   https://blog.rust-lang.org")
        );
        assert!(text.contains("2. Edition Guide"));
    }

    #[test]
    fn brave_parsing_strips_markup() {
        let results = parse_brave(&serde_json::from_str(BRAVE).unwrap());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Rust 2024 Edition");
        assert_eq!(
            results[0].snippet,
            "What's new in the 2024 edition & how to migrate."
        );
    }

    #[test]
    fn caps_results_and_handles_empty() {
        let many = json!({"web": {"results": (0..9).map(|i| json!({"title": format!("t{i}"), "url": "u", "description": "d"})).collect::<Vec<_>>()}});
        assert_eq!(parse_brave(&many).len(), MAX_RESULTS);
        assert!(parse_brave(&json!({})).is_empty());
        assert_eq!(format_results(None, &[]), "No results.");
    }

    #[test]
    fn long_snippets_are_clipped() {
        let s = snippet(&"word ".repeat(200));
        assert!(s.chars().count() <= SNIPPET_CHARS + 1);
        assert!(s.ends_with('…'));
    }
}
