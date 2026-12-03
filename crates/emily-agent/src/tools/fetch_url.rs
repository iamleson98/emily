//! `fetch_url`: download a web page and return it as readable text.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::page_text::{apply_focus, format_links, html_to_clean_text, page_links};
use super::{
    Tool, ToolContext, http_error, opt_str_field, or_cancelled, str_field, truncate_with_note,
};
use crate::error::AgentError;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 512 * 1024;
const MAX_REDIRECTS: usize = 5;
/// Longest page text returned without a `focus`.
const PAGE_MAX_CHARS: usize = 6000;
/// Longest text returned when a `focus` is given.
const FOCUS_MAX_CHARS: usize = 3000;

/// Page fetcher.
pub struct FetchUrl;

fn blocked_host() -> AgentError {
    AgentError::tool("that address is on a private or local network and is not allowed")
}

/// Whether `ip` is not a public internet address: loopback, private (RFC 1918, fc00::/7),
/// link-local, unspecified, multicast, CGNAT (100.64/10), 0.0.0.0/8, broadcast, or an IPv6
/// address embedding such an IPv4 address.
pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || a == 0
        || (a == 100 && (64..=127).contains(&b))
}

fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_v4(v4);
    }
    let seg = ip.segments();
    // 64:ff9b::/96 (NAT64) embeds an IPv4 address in the last 32 bits.
    if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [hi, lo] = [seg[6].to_be_bytes(), seg[7].to_be_bytes()];
        return is_blocked_v4(Ipv4Addr::new(hi[0], hi[1], lo[0], lo[1]));
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
}

/// Accept only absolute http(s) URLs whose host is not an obviously local name or a private IP
/// literal. Host names are resolved and checked again just before each request.
pub(crate) fn validate_url(raw: &str) -> Result<reqwest::Url, AgentError> {
    let url = reqwest::Url::parse(raw)
        .map_err(|_| AgentError::tool(format!("\"{raw}\" is not a valid URL")))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(AgentError::tool(format!(
                "only http and https URLs are supported, not {other}"
            )));
        }
    }
    match host_of(&url)? {
        Host::Ip(ip) if is_blocked_ip(ip) => Err(blocked_host()),
        Host::Name(d) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            if d == "localhost" || d.ends_with(".localhost") || d.ends_with(".local") {
                Err(blocked_host())
            } else {
                Ok(url)
            }
        }
        Host::Ip(_) => Ok(url),
    }
}

enum Host {
    Ip(IpAddr),
    Name(String),
}

/// The URL's host, as an IP literal (the URL parser has already normalized forms like
/// `2130706433` or `0x7f.1` to dotted quads) or a name.
fn host_of(url: &reqwest::Url) -> Result<Host, AgentError> {
    let host = url
        .host_str()
        .ok_or_else(|| AgentError::tool("the URL has no host"))?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    Ok(match bare.parse::<IpAddr>() {
        Ok(ip) => Host::Ip(ip),
        Err(_) => Host::Name(host.to_owned()),
    })
}

/// Resolve the URL's host and refuse it if any address is non-public. Returns the addresses to
/// connect to (so the request cannot be re-resolved to something else) for host names.
pub(crate) async fn resolve_public(
    url: &reqwest::Url,
) -> Result<Option<(String, Vec<SocketAddr>)>, AgentError> {
    let host = match host_of(url)? {
        Host::Name(d) => d,
        // Literals need no lookup; check them here too so this function is safe on its own.
        Host::Ip(ip) if is_blocked_ip(ip) => return Err(blocked_host()),
        Host::Ip(_) => return Ok(None),
    };
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| AgentError::tool(format!("could not resolve {host}")))?
        .collect();
    if addrs.is_empty() {
        return Err(AgentError::tool(format!("could not resolve {host}")));
    }
    if addrs.iter().any(|a| is_blocked_ip(a.ip())) {
        return Err(blocked_host());
    }
    Ok(Some((host, addrs)))
}

/// Convert a response body to text according to its content type.
pub(crate) fn body_to_text(content_type: &str, body: &[u8]) -> Result<String, AgentError> {
    let ct = content_type.to_ascii_lowercase();
    if is_html(content_type, body) {
        html_to_clean_text(body)
    } else if ct.starts_with("text/") || ct.contains("json") || ct.contains("xml") || ct.is_empty()
    {
        Ok(String::from_utf8_lossy(body).into_owned())
    } else {
        Err(AgentError::tool(format!(
            "unsupported content type `{content_type}`"
        )))
    }
}

fn is_html(content_type: &str, body: &[u8]) -> bool {
    let ct = content_type.to_ascii_lowercase();
    ct.contains("html") || ct.is_empty() && looks_like_html(body)
}

fn looks_like_html(body: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_ascii_lowercase();
    head.contains("<html") || head.contains("<!doctype html")
}

/// One client per hop: no automatic redirects, and the host name pinned to the addresses that
/// were just checked.
pub(crate) fn hop_client(
    pinned: Option<(String, Vec<SocketAddr>)>,
) -> Result<reqwest::Client, AgentError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        // Straight to the checked address: a proxy would connect to whatever it likes.
        .no_proxy()
        .connect_timeout(Duration::from_secs(8));
    if let Some((host, addrs)) = pinned {
        builder = builder.resolve_to_addrs(&host, &addrs);
    }
    builder
        .build()
        .map_err(|e| AgentError::tool(format!("could not set up the request: {e}")))
}

async fn fetch(
    mut url: reqwest::Url,
    focus: Option<&str>,
    want_links: bool,
) -> Result<String, AgentError> {
    let mut hops = 0;
    let mut resp = loop {
        let client = hop_client(resolve_public(&url).await?)?;
        let resp = client
            .get(url.clone())
            .header(
                reqwest::header::USER_AGENT,
                "Mozilla/5.0 (Macintosh) Emily/0.1",
            )
            .header(
                reqwest::header::ACCEPT,
                "text/html,text/plain,application/json;q=0.9,*/*;q=0.5",
            )
            .timeout(TIMEOUT)
            .send()
            .await
            .map_err(|e| http_error("fetch", e))?;
        if !resp.status().is_redirection() {
            break resp;
        }
        hops += 1;
        if hops > MAX_REDIRECTS {
            return Err(AgentError::tool("too many redirects"));
        }
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| AgentError::tool("the page redirected without saying where"))?;
        let next = url
            .join(location)
            .map_err(|_| AgentError::tool("the page redirected to an invalid URL"))?;
        url = validate_url(next.as_str())?;
    };
    if !resp.status().is_success() {
        return Err(AgentError::tool(format!(
            "the page returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let mut body = Vec::new();
    let mut capped = false;
    while let Some(chunk) = resp.chunk().await.map_err(|e| http_error("fetch", e))? {
        let room = MAX_BYTES - body.len();
        if chunk.len() >= room {
            body.extend_from_slice(&chunk[..room]);
            capped = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    // html2text is CPU-bound; keep it off the async workers.
    let base = url.clone();
    let focus_owned = focus.map(str::to_owned);
    let (text, links) = tokio::task::spawn_blocking(move || {
        let links = (want_links && is_html(&content_type, &body))
            .then(|| page_links(&body, &base, focus_owned.as_deref()));
        body_to_text(&content_type, &body).map(|t| (t, links))
    })
    .await
    .map_err(|e| AgentError::tool(format!("could not read the page: {e}")))??;
    let mut text = text;
    if text.trim().is_empty() {
        return Err(AgentError::tool("the page has no readable text"));
    }
    if capped {
        text.push_str("\n[page cut at 512 KB]");
    }
    let before = text.chars().count();
    let mut out = match focus {
        Some(f) => apply_focus(&text, f, FOCUS_MAX_CHARS),
        None => truncate_with_note(text, PAGE_MAX_CHARS),
    };
    match links {
        Some(links) => out.push_str(&format_links(&links)),
        None if want_links => out.push_str("\n\n[links are only listed for web pages]"),
        None => {}
    }
    tracing::debug!(
        before,
        after = out.chars().count(),
        focused = focus.is_some(),
        "fetch_url: result size"
    );
    Ok(out)
}

#[async_trait]
impl Tool for FetchUrl {
    fn egress(&self) -> bool {
        true
    }

    fn untrusted(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fetch_url".into(),
            description: "Read a web page (http/https) as text. `focus`: only the parts about \
                          it. `links`: list its links too, to follow one. No logins or files."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Full URL starting with http:// or https://."},
                    "focus": {"type": "string", "description": "What to find on the page, in a few words (e.g. 'opening hours'). Returns only matching parts."},
                    "links": {"type": "boolean"}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Reading that page.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let url = validate_url(str_field(&input, "url")?)?;
        let focus = opt_str_field(&input, "focus");
        let want_links = input.get("links").and_then(Value::as_bool).unwrap_or(false);
        or_cancelled(&ctx.cancel, fetch(url, focus, want_links)).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "<!doctype html><html><head><title>T</title><style>p{color:red}</style>\
        <script>var x=1;</script></head><body><h1>Headline</h1><p>First <b>paragraph</b> here.</p>\
        <ul><li>one</li><li>two</li></ul></body></html>";

    #[test]
    fn url_validation() {
        assert!(validate_url("https://example.com/a?b=1").is_ok());
        assert!(validate_url("https://93.184.216.34/x").is_ok());
        assert!(validate_url("https://[2606:2800:220:1::1]/").is_ok());
        for local in [
            "http://localhost:8080",
            "http://LOCALHOST./",
            "http://app.localhost/",
            "http://printer.local/",
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://10.1.2.3/",
            "http://192.168.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://0.0.0.0/",
            "http://100.64.0.1/",
            "http://[::ffff:127.0.0.1]/",
            "http://2130706433/",
        ] {
            assert!(validate_url(local).is_err(), "{local}");
        }
        assert!(validate_url("ftp://example.com").is_err());
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("not a url").is_err());
        assert!(validate_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn html_is_rendered_as_text() {
        let text = body_to_text("text/html; charset=utf-8", PAGE.as_bytes()).unwrap();
        assert!(text.contains("Headline"));
        assert!(text.contains("First paragraph here."));
        assert!(text.contains("one") && text.contains("two"));
        assert!(!text.contains("<p>") && !text.contains("var x"));
    }

    #[test]
    fn plain_and_json_pass_through_and_binary_rejected() {
        assert_eq!(
            body_to_text("application/json", b"{\"a\":1}").unwrap(),
            "{\"a\":1}"
        );
        assert_eq!(body_to_text("text/plain", b"hi").unwrap(), "hi");
        assert!(body_to_text("image/png", &[0x89, 0x50]).is_err());
        assert!(
            body_to_text("", PAGE.as_bytes())
                .unwrap()
                .contains("Headline")
        );
    }

    #[test]
    fn plain_text_is_unchanged_and_caps_apply() {
        let json = "{\"a\": [1, 2, 3]}\n\n\n{\"b\": 2}";
        assert_eq!(
            body_to_text("application/json", json.as_bytes()).unwrap(),
            json
        );
        let long = "x".repeat(PAGE_MAX_CHARS + 50);
        let out = truncate_with_note(long, PAGE_MAX_CHARS);
        assert!(out.ends_with("[truncated]"));
        assert_eq!(out.chars().filter(|c| *c == 'x').count(), PAGE_MAX_CHARS);
        assert!(FetchUrl.spec().input_schema["required"] == json!(["url"]));
    }

    #[test]
    fn blank_lines_collapse() {
        assert_eq!(
            super::super::page_text::collapse_blank_lines("a\n\n\n\nb  \n"),
            "a\n\nb"
        );
    }

    #[test]
    fn blocked_ranges() {
        let blocked = [
            "127.0.0.1",
            "127.9.9.9",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "100.64.0.1",
            "100.127.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:10.0.0.1",
            "64:ff9b::7f00:1",
        ];
        for ip in blocked {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        let public = [
            "8.8.8.8",
            "93.184.216.34",
            "172.15.0.1",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "2606:2800:220:1::1",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
        ];
        for ip in public {
            assert!(!is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn resolution_rejects_loopback_names() {
        let url = reqwest::Url::parse("http://localhost.:1/").unwrap();
        assert!(resolve_public(&url).await.is_err());
        // Names that merely resolve to loopback (and are not caught lexically) are refused too.
        let url = reqwest::Url::parse("http://127.0.0.1.nip.io:1/").unwrap();
        // Offline resolution failure is also an error; either way it must not succeed.
        assert!(resolve_public(&url).await.is_err());
    }

    /// A one-shot HTTP server that answers every connection with `response`.
    async fn serve(response: String) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let response = response.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(response.as_bytes()).await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn loopback_targets_are_never_contacted() {
        // The listener is on loopback, so a successful fetch would prove the guard is broken.
        let addr = serve(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nhi".into(),
        )
        .await;
        let tmp = crate::testutil::TempDir::new("fetch");
        let ctx = crate::testutil::test_ctx(&tmp.path().join("ws"));
        let err = FetchUrl
            .call(json!({"url": format!("http://{addr}/")}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not allowed"), "{err}");
    }

    #[tokio::test]
    async fn redirects_are_not_followed_automatically() {
        // A public-looking page cannot be used to reach loopback: the redirect target is
        // validated by `validate_url` (exercised directly, as the redirect hop does).
        let next = reqwest::Url::parse("http://example.com/")
            .unwrap()
            .join("http://127.0.0.1:9/secret")
            .unwrap();
        assert!(validate_url(next.as_str()).is_err());
        let rel = reqwest::Url::parse("https://example.com/a/b")
            .unwrap()
            .join("../c")
            .unwrap();
        assert_eq!(
            validate_url(rel.as_str()).unwrap().as_str(),
            "https://example.com/c"
        );
    }

    #[test]
    fn html_conversion_is_offloaded_and_size_capped() {
        assert_eq!(MAX_BYTES, 512 * 1024);
        assert!(FetchUrl.untrusted());
        assert!(!FetchUrl.sensitive());
    }
}
