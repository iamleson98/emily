//! A small Microsoft Graph client: bearer token, paging, retries on throttling and readable
//! errors. Tools use it through [`Graph::connect`].
//!
//! Nothing here can send an email: requests whose path mentions sending are refused before
//! they leave the program.

use std::time::Duration;

use serde_json::Value;

use super::auth;
use crate::error::AgentError;
use crate::tools::ToolContext;

/// The Graph API root.
pub const BASE: &str = "https://graph.microsoft.com/v1.0";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest wait for a throttled request (`Retry-After`).
const MAX_RETRY_WAIT: Duration = Duration::from_secs(8);
/// Most pages followed in one listing.
const MAX_PAGES: usize = 10;

/// A signed-in connection to Microsoft Graph.
pub struct Graph {
    http: reqwest::Client,
    token: String,
}

/// A reply that was not a success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphFailure {
    /// HTTP status.
    pub status: u16,
    /// What to tell the model.
    pub message: String,
}

impl GraphFailure {
    fn into_agent_error(self) -> AgentError {
        AgentError::tool(self.message)
    }
}

/// Words to turn a failed reply into a sentence for the model.
pub fn describe_failure(status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            let e = v.get("error")?;
            let msg = e.get("message").and_then(Value::as_str).unwrap_or("");
            let code = e.get("code").and_then(Value::as_str).unwrap_or("");
            Some(if msg.is_empty() {
                code.to_owned()
            } else {
                msg.to_owned()
            })
        })
        .unwrap_or_default();
    let detail: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let detail: String = detail.chars().take(200).collect();
    match status {
        401 => "Microsoft did not accept the sign-in. Tell the user to run `emily account login` again.".into(),
        403 => format!(
            "Microsoft says this account may not do that{}. The user may need to run `emily account login` again to allow it, or the account type does not support it.",
            if detail.is_empty() { String::new() } else { format!(" ({detail})") }
        ),
        404 => "Microsoft could not find that item.".into(),
        429 => "Microsoft is busy right now (too many requests). Try again in a minute.".into(),
        500..=599 => format!(
            "Microsoft had a problem on its side (HTTP {status}). Try again in a moment."
        ),
        _ => format!(
            "Microsoft refused the request (HTTP {status}){}.",
            if detail.is_empty() { String::new() } else { format!(": {detail}") }
        ),
    }
}

/// Is `url` (from `@odata.nextLink`) on the Graph API? A next link is followed with the token
/// attached, so one pointing anywhere else is never used.
pub fn is_graph_url(url: &str) -> bool {
    url.starts_with("https://graph.microsoft.com/")
}

/// Refuse paths that could send mail.
fn check_path(path: &str) -> Result<(), AgentError> {
    let lower = path.to_ascii_lowercase();
    if lower.contains("/send") || lower.contains("sendmail") {
        return Err(AgentError::tool("sending mail is not allowed"));
    }
    Ok(())
}

/// A seconds count from a `Retry-After` header, capped.
fn retry_wait(header: Option<&str>) -> Duration {
    let secs = header
        .and_then(|h| h.trim().parse::<u64>().ok())
        .unwrap_or(2);
    Duration::from_secs(secs.max(1)).min(MAX_RETRY_WAIT)
}

impl Graph {
    /// Sign in with the saved refresh token (see [`auth`]); the error text tells the model what
    /// the user has to do when there is none.
    pub async fn connect(ctx: &ToolContext) -> Result<Self, AgentError> {
        let token = auth::access_token(&ctx.http, &ctx.config.microsoft)
            .await
            .map_err(|e| AgentError::tool(e.to_string()))?;
        Ok(Self {
            http: ctx.http.clone(),
            token,
        })
    }

    fn url(path: &str) -> String {
        if path.starts_with("https://") {
            path.to_owned()
        } else {
            format!("{BASE}{path}")
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<(&'static str, Vec<u8>)>,
        accept: &str,
    ) -> Result<String, GraphFailure> {
        let url = Self::url(path);
        for attempt in 0..2 {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&self.token)
                .header("Accept", accept)
                // Times come back in UTC; the tools convert them to the local time themselves.
                .header("Prefer", "outlook.timezone=\"UTC\"")
                .timeout(REQUEST_TIMEOUT);
            if let Some((content_type, bytes)) = &body {
                req = req
                    .header("Content-Type", *content_type)
                    .body(bytes.clone());
            }
            let resp = req.send().await.map_err(|e| GraphFailure {
                status: 0,
                message: format!("could not reach Microsoft ({})", e.without_url()),
            })?;
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let text = resp.text().await.unwrap_or_default();
            if (200..300).contains(&status) {
                return Ok(text);
            }
            if (status == 429 || status == 503) && attempt == 0 {
                tokio::time::sleep(retry_wait(retry_after.as_deref())).await;
                continue;
            }
            return Err(GraphFailure {
                status,
                message: describe_failure(status, &text),
            });
        }
        Err(GraphFailure {
            status: 429,
            message: describe_failure(429, ""),
        })
    }

    /// GET and parse JSON, keeping the status of a failure.
    pub async fn try_get(&self, path: &str) -> Result<Value, GraphFailure> {
        let text = self
            .send(reqwest::Method::GET, path, None, "application/json")
            .await?;
        serde_json::from_str(&text).map_err(|_| GraphFailure {
            status: 0,
            message: "Microsoft sent an answer Emily could not read.".into(),
        })
    }

    /// GET and parse JSON.
    pub async fn get(&self, path: &str) -> Result<Value, AgentError> {
        self.try_get(path)
            .await
            .map_err(GraphFailure::into_agent_error)
    }

    /// GET a collection, following `@odata.nextLink`, until `max_items` are collected.
    pub async fn get_all(&self, path: &str, max_items: usize) -> Result<Vec<Value>, AgentError> {
        self.try_get_all(path, max_items)
            .await
            .map_err(GraphFailure::into_agent_error)
    }

    /// Like [`Graph::get_all`], keeping the status of a failure.
    pub async fn try_get_all(
        &self,
        path: &str,
        max_items: usize,
    ) -> Result<Vec<Value>, GraphFailure> {
        let mut out = Vec::new();
        let mut next = path.to_owned();
        for _ in 0..MAX_PAGES {
            let page = self.try_get(&next).await?;
            if let Some(items) = page.get("value").and_then(Value::as_array) {
                out.extend(items.iter().cloned());
            }
            if out.len() >= max_items {
                out.truncate(max_items);
                break;
            }
            match page.get("@odata.nextLink").and_then(Value::as_str) {
                Some(link) if is_graph_url(link) => next = link.to_owned(),
                _ => break,
            }
        }
        Ok(out)
    }

    /// GET a page of HTML (OneNote content).
    pub async fn get_html(&self, path: &str) -> Result<String, AgentError> {
        self.send(reqwest::Method::GET, path, None, "text/html")
            .await
            .map_err(GraphFailure::into_agent_error)
    }

    /// POST JSON and parse the answer.
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, AgentError> {
        check_path(path)?;
        let bytes = serde_json::to_vec(body).map_err(|e| AgentError::tool(e.to_string()))?;
        let text = self
            .send(
                reqwest::Method::POST,
                path,
                Some(("application/json", bytes)),
                "application/json",
            )
            .await
            .map_err(GraphFailure::into_agent_error)?;
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// POST an HTML page (OneNote) and parse the answer.
    pub async fn post_html(&self, path: &str, html: &str) -> Result<Value, AgentError> {
        check_path(path)?;
        let text = self
            .send(
                reqwest::Method::POST,
                path,
                Some(("text/html", html.as_bytes().to_vec())),
                "application/json",
            )
            .await
            .map_err(GraphFailure::into_agent_error)?;
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// PATCH JSON.
    pub async fn patch(&self, path: &str, body: &Value) -> Result<Value, AgentError> {
        check_path(path)?;
        let bytes = serde_json::to_vec(body).map_err(|e| AgentError::tool(e.to_string()))?;
        let text = self
            .send(
                reqwest::Method::PATCH,
                path,
                Some(("application/json", bytes)),
                "application/json",
            )
            .await
            .map_err(GraphFailure::into_agent_error)?;
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failures_are_explained_in_plain_words() {
        let body = r#"{"error":{"code":"ErrorAccessDenied","message":"Access is denied.\r\nCheck credentials"}}"#;
        let m = describe_failure(403, body);
        assert!(m.contains("Access is denied. Check credentials"), "{m}");
        assert!(m.contains("emily account login"));
        assert!(describe_failure(401, "").contains("emily account login"));
        assert!(describe_failure(404, "{}").contains("could not find"));
        assert!(describe_failure(429, "").contains("busy"));
        assert!(describe_failure(502, "<html>").contains("HTTP 502"));
        let m = describe_failure(
            400,
            r#"{"error":{"code":"BadRequest","message":"Bad date"}}"#,
        );
        assert_eq!(m, "Microsoft refused the request (HTTP 400): Bad date.");
    }

    #[test]
    fn next_links_must_stay_on_graph() {
        assert!(is_graph_url(
            "https://graph.microsoft.com/v1.0/me/events?$skip=10"
        ));
        assert!(!is_graph_url("https://evil.example/graph.microsoft.com/"));
        assert!(!is_graph_url("http://graph.microsoft.com/v1.0/me"));
        assert!(!is_graph_url("https://graph.microsoft.com.evil.example/"));
    }

    #[test]
    fn paths_get_the_base_and_full_links_stay_as_they_are() {
        assert_eq!(Graph::url("/me"), "https://graph.microsoft.com/v1.0/me");
        assert_eq!(
            Graph::url("https://graph.microsoft.com/v1.0/me/events?$skip=5"),
            "https://graph.microsoft.com/v1.0/me/events?$skip=5"
        );
    }

    #[test]
    fn retry_waits_are_capped() {
        assert_eq!(retry_wait(Some("3")), Duration::from_secs(3));
        assert_eq!(retry_wait(Some("120")), MAX_RETRY_WAIT);
        assert_eq!(retry_wait(None), Duration::from_secs(2));
        assert_eq!(retry_wait(Some("0")), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn nothing_that_sends_mail_can_be_requested() {
        let g = Graph {
            http: reqwest::Client::new(),
            token: "t".into(),
        };
        for path in [
            "/me/sendMail",
            "/me/messages/AAA/send",
            "/me/messages/AAA/SEND",
            "/me/messages/AAA/sendX",
        ] {
            assert!(g.post(path, &json!({})).await.is_err(), "{path}");
            assert!(g.post_html(path, "<p/>").await.is_err(), "{path}");
            assert!(g.patch(path, &json!({})).await.is_err(), "{path}");
        }
    }
}
