//! Shared HTTP plumbing: client construction, header handling and retry with backoff.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;

use crate::EventStream;
use crate::error::LlmError;

/// Number of retries after the first attempt.
const MAX_RETRIES: usize = 3;
/// Timeouts and connection failures are retried at most this many times: when the network or
/// server is that unresponsive, waiting through more attempts only leaves the user in silence.
const MAX_TRANSPORT_RETRIES: usize = 1;
/// Base backoff delays for retries 1..=3.
const BACKOFF: [Duration; MAX_RETRIES] = [
    Duration::from_millis(500),
    Duration::from_millis(1500),
    Duration::from_millis(4000),
];
/// Largest `Retry-After` we are willing to wait for.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);
/// Longest error message kept from a response body.
const MAX_ERROR_CHARS: usize = 300;

/// How long an idle connection stays in the pool.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// TCP keep-alive probes, so a dead connection is noticed and a NAT mapping stays open.
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
/// HTTP/2 PING interval while idle (one tiny frame) and how long to wait for the answer before
/// the connection is dropped and the next request opens a fresh one.
const HTTP2_PING_EVERY: Duration = Duration::from_secs(25);
const HTTP2_PING_TIMEOUT: Duration = Duration::from_secs(10);

/// Build the shared per-provider client. There is no total timeout (streams can be long); the
/// read timeout bounds the gap between chunks instead.
pub(crate) fn build_client(connect_timeout: Duration) -> Result<Client, LlmError> {
    Ok(Client::builder()
        .connect_timeout(connect_timeout)
        .read_timeout(crate::sse::IDLE_TIMEOUT)
        // Keep the one connection alive between turns (the default drops it after 90 s idle, and
        // a NAT or the server may close a silent one sooner): a request on a live connection
        // skips DNS, TCP and TLS (measured 40-70 ms to api.deepseek.com, more on a bad network).
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .tcp_keepalive(TCP_KEEPALIVE)
        .http2_keep_alive_interval(HTTP2_PING_EVERY)
        .http2_keep_alive_timeout(HTTP2_PING_TIMEOUT)
        .http2_keep_alive_while_idle(true)
        .user_agent(concat!("emily/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// Convert user-configured extra headers into a (sensitive) [`HeaderMap`].
pub(crate) fn header_map(extra: &BTreeMap<String, String>) -> Result<HeaderMap, LlmError> {
    let mut map = HeaderMap::new();
    for (k, v) in extra {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|_| LlmError::Config(format!("invalid header name `{k}`")))?;
        let mut value = HeaderValue::from_str(v)
            .map_err(|_| LlmError::Config(format!("invalid value for header `{k}`")))?;
        value.set_sensitive(true);
        map.insert(name, value);
    }
    Ok(map)
}

/// A sensitive header value (for API keys).
pub(crate) fn secret_header(
    name: &str,
    value: &str,
) -> Result<(HeaderName, HeaderValue), LlmError> {
    let n = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| LlmError::Config(format!("invalid header name `{name}`")))?;
    let mut v = HeaderValue::from_str(value).map_err(|_| {
        LlmError::Config("API key contains characters not allowed in a header".into())
    })?;
    v.set_sensitive(true);
    Ok((n, v))
}

/// A temperature as clean JSON (`0.2`, not `0.20000000298023224`).
pub(crate) fn temperature_json(t: f32) -> Value {
    t.to_string()
        .parse::<f64>()
        .map_or(Value::Null, |f| serde_json::json!(f))
}

/// Strip trailing slashes from a base URL.
pub(crate) fn normalize_base(base: &str) -> String {
    base.trim().trim_end_matches('/').to_string()
}

/// Extract a human-readable message from an error body, truncated to 300 characters.
pub(crate) fn error_message(body: &str) -> String {
    let from_json = serde_json::from_str::<Value>(body).ok().and_then(|v| {
        let err = v.get("error").unwrap_or(&v);
        match err {
            Value::String(s) => Some(s.clone()),
            Value::Object(_) => err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        }
        .or_else(|| v.get("message").and_then(Value::as_str).map(str::to_owned))
    });
    truncate(from_json.as_deref().unwrap_or(body).trim(), MAX_ERROR_CHARS)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// Map a failed HTTP status plus body to an [`LlmError`].
pub(crate) fn status_error(provider: &str, status: StatusCode, body: &str) -> LlmError {
    if matches!(status.as_u16(), 401 | 403) {
        return LlmError::Auth {
            provider: provider.to_string(),
            status: status.as_u16(),
        };
    }
    LlmError::Api {
        provider: provider.to_string(),
        status: status.as_u16(),
        message: error_message(body),
    }
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let secs: f64 = headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(secs).min(MAX_RETRY_AFTER))
}

/// Delay before retry number `retry` (0-based), jittered by +-25% using `unit` in `[0, 1)`.
pub(crate) fn backoff_delay(retry: usize, unit: f64) -> Duration {
    let base = BACKOFF[retry.min(MAX_RETRIES - 1)];
    base.mul_f64(0.75 + 0.5 * unit.clamp(0.0, 1.0))
}

fn jitter_unit() -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    f64::from(nanos % 1000) / 1000.0
}

/// Whether a failed attempt may be retried, given the retries already made (`retry`) and how many
/// of them followed a timeout or connect error (`transport_retries`).
pub(crate) fn may_retry(err: &LlmError, retry: usize, transport_retries: usize) -> bool {
    if retry >= MAX_RETRIES || !err.is_retryable() {
        return false;
    }
    !is_transport_failure(err) || transport_retries < MAX_TRANSPORT_RETRIES
}

fn is_transport_failure(err: &LlmError) -> bool {
    matches!(err, LlmError::Http(e) if e.is_timeout() || e.is_connect())
}

/// Send the request built by `make`, retrying retryable failures (see
/// [`LlmError::is_retryable`]) up to three times with jittered exponential backoff; timeouts and
/// connection errors are retried at most once.
/// Returns the first successful response.
pub(crate) async fn send_with_retry(
    provider: &str,
    model: &str,
    make: impl Fn() -> RequestBuilder,
) -> Result<Response, LlmError> {
    let mut retry = 0;
    let mut transport_retries = 0;
    loop {
        let (err, hint) = match make().send().await {
            Ok(resp) if resp.status().is_success() => return Ok(resp),
            Ok(resp) => {
                let status = resp.status();
                let hint = retry_after(resp.headers());
                let body = resp.text().await.unwrap_or_default();
                (status_error(provider, status, &body), hint)
            }
            Err(e) => (LlmError::Http(e), None),
        };
        if !may_retry(&err, retry, transport_retries) {
            return Err(err);
        }
        if is_transport_failure(&err) {
            transport_retries += 1;
        }
        let delay = hint.unwrap_or_else(|| backoff_delay(retry, jitter_unit()));
        tracing::warn!(provider, model, attempt = retry + 1, ?delay, error = %err, "request failed; retrying");
        tokio::time::sleep(delay).await;
        retry += 1;
    }
}

/// Run `open` (connect, send, and read the first event of the stream). With a `deadline`, fail with
/// [`LlmError::Timeout`] if the first event has not arrived in time. The first event is
/// delivered through the returned stream.
pub(crate) async fn with_first_event_deadline(
    provider: &str,
    deadline: Option<Duration>,
    open: impl std::future::Future<Output = Result<EventStream, LlmError>>,
) -> Result<EventStream, LlmError> {
    let Some(deadline) = deadline else {
        return open.await;
    };
    let first = async {
        let mut stream = open.await?;
        Ok::<_, LlmError>(match stream.next().await {
            Some(first) => futures::stream::once(std::future::ready(first))
                .chain(stream)
                .boxed(),
            None => futures::stream::empty().boxed(),
        })
    };
    match tokio::time::timeout(deadline, first).await {
        Ok(result) => result,
        Err(_) => Err(LlmError::Timeout {
            provider: provider.to_string(),
        }),
    }
}

/// Open (and pool) a connection to `url`'s host with a cheap unauthenticated HEAD request.
/// The response status is irrelevant; errors are logged at debug level and ignored.
pub(crate) async fn warm(client: &Client, url: &str) {
    let started = std::time::Instant::now();
    match client
        .head(url)
        .timeout(Duration::from_secs(3))
        .send()
        .await
    {
        Ok(_) => tracing::debug!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "connection warmed"
        ),
        Err(e) => tracing::debug!(error = %e, "connection warm-up failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_builds_with_keep_alive_settings() {
        assert!(build_client(Duration::from_secs(5)).is_ok());
        assert!(HTTP2_PING_TIMEOUT < HTTP2_PING_EVERY);
        assert!(TCP_KEEPALIVE < POOL_IDLE_TIMEOUT);
    }

    #[test]
    fn extracts_nested_error_message() {
        assert_eq!(
            error_message(r#"{"error":{"message":"bad key","type":"x"}}"#),
            "bad key"
        );
        assert_eq!(error_message(r#"{"error":"plain"}"#), "plain");
        assert_eq!(
            error_message(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
            ),
            "Overloaded"
        );
        assert_eq!(error_message("  upstream timeout "), "upstream timeout");
    }

    #[test]
    fn truncates_long_messages() {
        let body = "x".repeat(1000);
        let m = error_message(&body);
        assert_eq!(m.chars().count(), 301);
        assert!(m.ends_with('…'));
    }

    #[test]
    fn status_mapping() {
        assert!(matches!(
            status_error("p", StatusCode::UNAUTHORIZED, ""),
            LlmError::Auth { status: 401, .. }
        ));
        assert!(matches!(
            status_error("p", StatusCode::FORBIDDEN, ""),
            LlmError::Auth { status: 403, .. }
        ));
        let e = status_error(
            "p",
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"slow"}}"#,
        );
        assert!(e.is_retryable());
        assert!(e.to_string().contains("slow"));
        assert!(!status_error("p", StatusCode::BAD_REQUEST, "").is_retryable());
    }

    #[test]
    fn backoff_schedule_and_jitter_bounds() {
        assert_eq!(backoff_delay(0, 0.5), Duration::from_millis(500));
        assert_eq!(backoff_delay(1, 0.5), Duration::from_millis(1500));
        assert_eq!(backoff_delay(2, 0.5), Duration::from_millis(4000));
        assert_eq!(backoff_delay(0, 0.0), Duration::from_millis(375));
        assert!(backoff_delay(2, 0.999) < Duration::from_millis(5000));
    }

    async fn transport_errors() -> (LlmError, LlmError) {
        // Connection refused.
        let connect = Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        assert!(connect.is_connect());
        // A server that accepts and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _held = listener.accept().await;
            std::future::pending::<()>().await;
        });
        let timeout = Client::new()
            .get(url)
            .timeout(Duration::from_millis(50))
            .send()
            .await
            .unwrap_err();
        assert!(timeout.is_timeout());
        (LlmError::Http(connect), LlmError::Http(timeout))
    }

    #[tokio::test]
    async fn timeouts_and_connect_errors_retry_at_most_once() {
        let (connect, timeout) = transport_errors().await;
        for err in [&connect, &timeout] {
            assert!(may_retry(err, 0, 0), "first retry allowed");
            assert!(!may_retry(err, 1, 1), "second transport retry refused");
            assert!(!may_retry(err, 0, 1));
        }
    }

    #[test]
    fn other_retryable_statuses_keep_the_three_retry_policy() {
        let overloaded = status_error("p", StatusCode::from_u16(529).unwrap(), "");
        let busy = status_error("p", StatusCode::TOO_MANY_REQUESTS, "");
        for err in [&overloaded, &busy] {
            assert!(may_retry(err, 0, 0) && may_retry(err, 1, 1) && may_retry(err, 2, 1));
            assert!(!may_retry(err, 3, 0));
        }
        assert!(!may_retry(
            &status_error("p", StatusCode::BAD_REQUEST, ""),
            0,
            0
        ));
        assert!(!may_retry(
            &LlmError::Timeout {
                provider: "p".into()
            },
            0,
            0
        ));
    }

    fn events(items: Vec<Result<crate::StreamEvent, LlmError>>) -> EventStream {
        futures::stream::iter(items).boxed()
    }

    #[tokio::test]
    async fn first_event_deadline_passes_events_through_in_order() {
        let text = |t: &str| Ok(crate::StreamEvent::TextDelta(t.into()));
        let stream = with_first_event_deadline("p", Some(Duration::from_secs(5)), async {
            Ok(events(vec![text("a"), text("b")]))
        })
        .await
        .unwrap();
        let got: Vec<_> = stream.map(|e| e.unwrap()).collect().await;
        assert_eq!(
            got,
            [
                crate::StreamEvent::TextDelta("a".into()),
                crate::StreamEvent::TextDelta("b".into())
            ]
        );
        // No deadline: untouched; empty stream stays empty.
        let s = with_first_event_deadline("p", None, async { Ok(events(vec![])) })
            .await
            .unwrap();
        assert_eq!(s.count().await, 0);
        let s = with_first_event_deadline("p", Some(Duration::from_secs(1)), async {
            Ok(events(vec![]))
        })
        .await
        .unwrap();
        assert_eq!(s.count().await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn first_event_deadline_times_out_on_a_silent_stream_or_connect() {
        let silent = with_first_event_deadline("prov", Some(Duration::from_secs(12)), async {
            Ok(futures::stream::pending().boxed())
        })
        .await;
        assert!(matches!(silent, Err(LlmError::Timeout { provider }) if provider == "prov"));
        let stuck = with_first_event_deadline("prov", Some(Duration::from_secs(12)), async {
            std::future::pending::<Result<EventStream, LlmError>>().await
        })
        .await;
        assert!(matches!(stuck, Err(LlmError::Timeout { .. })));
        // Errors from opening are passed through, not turned into timeouts.
        let failed = with_first_event_deadline("prov", Some(Duration::from_secs(12)), async {
            Err::<EventStream, _>(LlmError::Config("x".into()))
        })
        .await;
        assert!(matches!(failed, Err(LlmError::Config(_))));
    }

    #[test]
    fn retry_after_is_capped() {
        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, HeaderValue::from_static("2"));
        assert_eq!(retry_after(&h), Some(Duration::from_secs(2)));
        h.insert(RETRY_AFTER, HeaderValue::from_static("120"));
        assert_eq!(retry_after(&h), Some(MAX_RETRY_AFTER));
        h.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Wed, 21 Oct 2026 07:28:00 GMT"),
        );
        assert_eq!(retry_after(&h), None);
    }

    #[test]
    fn header_validation() {
        let mut m = BTreeMap::new();
        m.insert("HTTP-Referer".to_string(), "https://x".to_string());
        assert!(header_map(&m).is_ok());
        m.insert("bad name".to_string(), "v".to_string());
        assert!(matches!(header_map(&m), Err(LlmError::Config(_))));
        assert_eq!(normalize_base("https://a/b//"), "https://a/b");
    }
}
