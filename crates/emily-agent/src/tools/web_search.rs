//! `web_search`: web search through DuckDuckGo (free, no key; the default), Tavily or Brave.

use std::time::Duration;

use async_trait::async_trait;
use emily_core::config::SearchProvider;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext, http_error, or_cancelled, str_field, truncate_result};
use crate::error::AgentError;

const TAVILY_URL: &str = "https://api.tavily.com/search";
const BRAVE_URL: &str = "https://api.search.brave.com/res/v1/web/search";
const DDG_HTML_URL: &str = "https://html.duckduckgo.com/html/";
const DDG_LITE_URL: &str = "https://lite.duckduckgo.com/lite/";
const DDG_LIMITED: &str = "DuckDuckGo is limiting searches right now; try again in a minute or use fetch_url on a site you know";
const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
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
    decode_entities(&out)
}

/// Decode the HTML entities that show up in search results.
#[allow(clippy::expect_used)] // the pattern is a literal, exercised by the tests
fn decode_entities(s: &str) -> String {
    static NUMERIC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let numeric = NUMERIC.get_or_init(|| {
        regex::Regex::new(r"&#(?:[xX]([0-9a-fA-F]{1,6})|([0-9]{1,7}));").expect("static regex")
    });
    let s = numeric.replace_all(s, |c: &regex::Captures| {
        let code = match (c.get(1), c.get(2)) {
            (Some(h), _) => u32::from_str_radix(h.as_str(), 16).ok(),
            (_, Some(d)) => d.as_str().parse().ok(),
            _ => None,
        };
        code.and_then(char::from_u32)
            .map_or_else(|| c[0].to_owned(), String::from)
    });
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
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
            "{provider} rejected the API key; the user can fix it with `emily keys set {provider}`"
        )),
        429 => AgentError::tool(format!("{provider} rate limit reached; try again later")),
        s => AgentError::tool(format!("{provider} search failed with HTTP {s}")),
    }
}

fn re(cell: &'static std::sync::OnceLock<regex::Regex>, pattern: &str) -> &'static regex::Regex {
    #[allow(clippy::expect_used)] // the patterns are literals, exercised by the tests
    cell.get_or_init(|| regex::Regex::new(pattern).expect("static regex"))
}

/// Resolve a DuckDuckGo result link (`//duckduckgo.com/l/?uddg=<encoded>&...`) to the real URL.
/// `None` for ads (`duckduckgo.com/y.js`) and unusable links.
fn resolve_ddg_url(href: &str) -> Option<String> {
    let href = decode_entities(href.trim());
    let real = match href.split_once("uddg=") {
        Some((_, rest)) => {
            let enc = rest.split('&').next().unwrap_or_default();
            urlencoding::decode(enc).ok()?.into_owned()
        }
        None => match href.strip_prefix("//") {
            Some(rest) => format!("https://{rest}"),
            None => href,
        },
    };
    if !real.starts_with("http://") && !real.starts_with("https://") {
        return None;
    }
    let after_scheme = real.split_once("://").map_or("", |(_, r)| r);
    let host_path = after_scheme.split(['?', '#']).next().unwrap_or_default();
    let (host, path) = host_path.split_once('/').unwrap_or((host_path, ""));
    let host = host.to_ascii_lowercase();
    let is_ddg = host == "duckduckgo.com" || host.ends_with(".duckduckgo.com");
    if is_ddg && (path.starts_with("y.js") || path.starts_with("l/")) {
        return None;
    }
    Some(real)
}

fn attr_href(tag: &str) -> Option<&str> {
    static HREF: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    re(&HREF, r#"href\s*=\s*["']([^"']*)["']"#)
        .captures(tag)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
}

fn flatten(s: &str) -> String {
    strip_tags(s)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse `html.duckduckgo.com/html/` result blocks; ads are skipped.
pub(crate) fn parse_ddg_html(html: &str) -> Vec<SearchResult> {
    static BLOCK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static TITLE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static SNIP: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let block = re(&BLOCK, r#"<div class="(result [^"]*)""#);
    let title = re(
        &TITLE,
        r#"(?s)(<a\s[^>]*class="[^"]*\bresult__a\b[^"]*"[^>]*>)(.*?)</a>"#,
    );
    let snip = re(
        &SNIP,
        r#"(?s)class="[^"]*\bresult__snippet\b[^"]*"[^>]*>(.*?)</(?:a|div|td|span)>"#,
    );
    let starts: Vec<(usize, bool)> = block
        .captures_iter(html)
        .filter_map(|c| {
            let m = c.get(0)?;
            let classes = c.get(1)?.as_str();
            Some((m.start(), classes.contains("result--ad")))
        })
        .collect();
    let mut out = Vec::new();
    for (i, (start, is_ad)) in starts.iter().enumerate() {
        if *is_ad {
            continue;
        }
        let end = starts.get(i + 1).map_or(html.len(), |(s, _)| *s);
        let chunk = &html[*start..end];
        let Some(t) = title.captures(chunk) else {
            continue;
        };
        let Some(url) = attr_href(&t[1]).and_then(resolve_ddg_url) else {
            continue;
        };
        let name = flatten(&t[2]);
        if name.is_empty() {
            continue;
        }
        out.push(SearchResult {
            title: name,
            url,
            snippet: snip
                .captures(chunk)
                .map(|c| snippet(&c[1]))
                .unwrap_or_default(),
        });
        if out.len() == MAX_RESULTS {
            break;
        }
    }
    out
}

/// Parse `lite.duckduckgo.com/lite/` (table layout); sponsored rows are skipped.
pub(crate) fn parse_ddg_lite(html: &str) -> Vec<SearchResult> {
    static LINK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static SNIP: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let link = re(
        &LINK,
        r#"(?s)(<a\s[^>]*class=["']result-link["'][^>]*>)(.*?)</a>"#,
    );
    let snip = re(&SNIP, r#"(?s)class=["']result-snippet["'][^>]*>(.*?)</td>"#);
    let anchors: Vec<_> = link.captures_iter(html).collect();
    let mut out = Vec::new();
    for (i, c) in anchors.iter().enumerate() {
        let (Some(whole), Some(tag), Some(text)) = (c.get(0), c.get(1), c.get(2)) else {
            continue;
        };
        let lead_start = i
            .checked_sub(1)
            .and_then(|p| anchors[p].get(0))
            .map_or(0, |m| m.end());
        if html[lead_start..whole.start()]
            .to_ascii_lowercase()
            .contains("sponsored")
        {
            continue;
        }
        let Some(url) = attr_href(tag.as_str()).and_then(resolve_ddg_url) else {
            continue;
        };
        let next = anchors
            .get(i + 1)
            .and_then(|n| n.get(0))
            .map_or(html.len(), |m| m.start());
        let name = flatten(text.as_str());
        if name.is_empty() {
            continue;
        }
        out.push(SearchResult {
            title: name,
            url,
            snippet: snip
                .captures(&html[whole.end()..next])
                .map(|s| snippet(&s[1]))
                .unwrap_or_default(),
        });
        if out.len() == MAX_RESULTS {
            break;
        }
    }
    out
}

/// Whether a DuckDuckGo page is a bot challenge rather than results.
fn is_ddg_challenge(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("anomaly")
        || lower.contains("unfortunately, bots use duckduckgo")
        || lower.contains("challenge-form")
}

/// Whether DuckDuckGo says the query genuinely matched nothing.
fn is_ddg_no_results(body: &str) -> bool {
    body.contains("no-results") || body.contains("No results.")
}

async fn ddg_fetch(
    base: &str,
    query: &str,
    ctx: &ToolContext,
) -> Result<(reqwest::StatusCode, String), AgentError> {
    let url = format!("{base}?q={}", urlencoding::encode(query));
    let resp = ctx
        .http
        .get(url)
        .header(reqwest::header::USER_AGENT, BROWSER_UA)
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
        )
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| http_error("web search", e))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| http_error("web search", e))?;
    Ok((status, body))
}

async fn ddg_search(query: &str, ctx: &ToolContext) -> Result<String, AgentError> {
    let mut no_results = false;
    for base in [DDG_HTML_URL, DDG_LITE_URL] {
        let (status, body) = ddg_fetch(base, query, ctx).await?;
        // 202 is DuckDuckGo's "come back later" for automated clients.
        if status.as_u16() == 202 || !status.is_success() {
            continue;
        }
        let results = if base == DDG_HTML_URL {
            parse_ddg_html(&body)
        } else {
            parse_ddg_lite(&body)
        };
        if !results.is_empty() {
            return Ok(truncate_result(format_results(None, &results)));
        }
        // Only an empty page can be a challenge; a result may legitimately mention "anomaly".
        if !is_ddg_challenge(&body) {
            no_results |= is_ddg_no_results(&body);
        }
    }
    if no_results {
        return Ok(format_results(None, &[]));
    }
    Err(AgentError::tool(DDG_LIMITED))
}

impl WebSearch {
    async fn search(&self, query: &str, ctx: &ToolContext) -> Result<String, AgentError> {
        if self.provider == SearchProvider::DuckDuckGo {
            return ddg_search(query, ctx).await;
        }
        let key_id = self.key_id();
        let key = tokio::task::spawn_blocking(move || emily_core::secrets::resolve(key_id, None))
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
    fn egress(&self) -> bool {
        true
    }

    fn untrusted(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_search".into(),
            description: "Search the web and return the top results (title, URL, snippet; some \
                          providers add a short answer). Use for news, recent events and facts you cannot answer \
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

    fn fixed_hint(&self) -> Option<String> {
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

    const DDG_HTML: &str = r#"<html><body><div class="serp__results">
      <div class="result results_links results_links_deep result--ad ">
        <div class="links_main links_deep result__body">
          <h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fduckduckgo.com%2Fy.js%3Fad_domain%3Dudemy.com&amp;rut=abc">Learn Rust - Ad</a></h2>
          <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fduckduckgo.com%2Fy.js%3Fad_domain%3Dudemy.com&amp;rut=abc">Buy a course</a>
        </div></div>
      <div class="result results_links results_links_deep web-result ">
        <div class="links_main links_deep result__body">
          <h2 class="result__title">
            <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust%2Dlang.org%2F&amp;rut=e13c">Rust Programming <b>Language</b></a>
          </h2>
          <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust%2Dlang.org%2F&amp;rut=e13c"><b>Rust</b> is blazingly fast &amp; memory-efficient.</a>
        </div></div>
      <div class="result results_links results_links_deep web-result ">
        <div class="links_main links_deep result__body">
          <h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fen.wikipedia.org%2Fwiki%2FRust_(programming_language)&amp;rut=f7df">Rust (programming language) - Wikipedia</a></h2>
          <a class="result__snippet" href="x">Rust&#x27;s design emphasizes safety.</a>
        </div></div>
    </div></body></html>"#;

    const DDG_LITE: &str = r#"<html><body><table>
      <tr><td>Sponsored</td></tr>
      <tr><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fduckduckgo.com%2Fy.js%3Fad%3D1" class='result-link'>Ad title</a></td></tr>
      <tr><td class='result-snippet'>An ad</td></tr>
      <tr><td>1.&nbsp;</td><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust-lang.org%2Fbook%2F&amp;rut=1" class='result-link'>The Rust Book</a></td></tr>
      <tr><td class='result-snippet'>Learn <b>Rust</b> from the book.</td></tr>
      <tr><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fcrates.io%2F&amp;rut=2" class='result-link'>crates.io</a></td></tr>
      <tr><td class='result-snippet'>The Rust package registry.</td></tr>
    </table></body></html>"#;

    #[test]
    fn ddg_html_parses_results_and_skips_ads() {
        let results = parse_ddg_html(DDG_HTML);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Rust Programming Language");
        assert_eq!(results[0].url, "https://rust-lang.org/");
        assert_eq!(
            results[0].snippet,
            "Rust is blazingly fast & memory-efficient."
        );
        assert_eq!(
            results[1].url,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(results[1].snippet, "Rust's design emphasizes safety.");
        let text = format_results(None, &results);
        assert!(text.starts_with("1. Rust Programming Language\n   https://rust-lang.org/"));
    }

    #[test]
    fn ddg_ad_links_are_dropped_even_without_marker() {
        let html = DDG_HTML.replace("result--ad", "");
        assert_eq!(parse_ddg_html(&html).len(), 2);
    }

    #[test]
    fn ddg_lite_parses_table_layout() {
        let results = parse_ddg_lite(DDG_LITE);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "The Rust Book");
        assert_eq!(results[0].url, "https://doc.rust-lang.org/book/");
        assert_eq!(results[0].snippet, "Learn Rust from the book.");
        assert_eq!(results[1].url, "https://crates.io/");
    }

    #[test]
    fn ddg_challenge_and_empty_pages() {
        let challenge = r#"<html><body><div class="anomaly-modal__modal">Unfortunately, bots use DuckDuckGo too.</div></body></html>"#;
        assert!(parse_ddg_html(challenge).is_empty());
        assert!(is_ddg_challenge(challenge));
        assert!(!is_ddg_challenge(DDG_HTML));
        assert!(is_ddg_no_results(
            r#"<div class="no-results">No results.</div>"#
        ));
        assert!(parse_ddg_html("").is_empty());
        assert!(parse_ddg_lite("").is_empty());
    }

    #[test]
    fn ddg_url_resolution() {
        assert_eq!(
            resolve_ddg_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fa.com%2Fx%3Fq%3D1&amp;rut=z"),
            Some("https://a.com/x?q=1".into())
        );
        assert_eq!(
            resolve_ddg_url("https://example.com/p"),
            Some("https://example.com/p".into())
        );
        assert_eq!(resolve_ddg_url("//duckduckgo.com/y.js?ad=1"), None);
        assert_eq!(resolve_ddg_url("javascript:void(0)"), None);
    }

    #[test]
    fn ddg_results_are_capped() {
        let one = DDG_HTML
            .split("<div class=\"result results_links results_links_deep web-result \">")
            .nth(1)
            .unwrap();
        let html: String = (0..9)
            .map(|_| {
                format!("<div class=\"result results_links results_links_deep web-result \">{one}")
            })
            .collect();
        assert_eq!(parse_ddg_html(&html).len(), MAX_RESULTS);
    }

    #[test]
    fn long_snippets_are_clipped() {
        let s = snippet(&"word ".repeat(200));
        assert!(s.chars().count() <= SNIPPET_CHARS + 1);
        assert!(s.ends_with('…'));
    }
}
