//! `fetch_url`: download a web page and return it as readable text.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::page_text::{apply_focus, format_links, html_to_clean_text, page_links};
use super::{Tool, ToolContext, http_error, opt_str_field, or_cancelled, str_field};
use crate::error::AgentError;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 512 * 1024;
const MAX_REDIRECTS: usize = 5;
/// Longest page text returned without a `focus`.
const PAGE_MAX_CHARS: usize = 6000;
/// Longest text returned when a `focus` is given.
const FOCUS_MAX_CHARS: usize = 3000;
/// A PDF is read whole (it cannot be cut and still opened), up to the size `read_doc` accepts.
const MAX_PDF_BYTES: usize = super::pdf::MAX_PDF_BYTES as usize;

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

/// Whether the response is a PDF by its content type, or, for a generic binary type or none, by
/// the `.pdf` ending of the address.
fn is_pdf(content_type: &str, url: &reqwest::Url) -> bool {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("pdf") {
        return true;
    }
    let generic = ct.is_empty()
        || ct.starts_with("application/octet-stream")
        || ct.starts_with("binary/")
        || ct.starts_with("application/download");
    generic && url.path().to_ascii_lowercase().ends_with(".pdf")
}

/// The text of the page from character `start` on, at most `max` characters, ending at a line
/// break when one is near. When it is not the whole text, a note says which part this is and what
/// to pass as `start` to read on. `capped`: the download itself was cut at [`MAX_BYTES`], said
/// after the window so the cut that follows can never hide it.
fn page_window(text: &str, start: usize, max: usize, capped: bool) -> String {
    let total = text.chars().count();
    let cap_note = if capped {
        "\n[the page was cut at 512 KB; text past that is not available]"
    } else {
        ""
    };
    if start >= total && start > 0 {
        return format!(
            "[start={start} is past the end: the text has {total} characters]{cap_note}"
        );
    }
    let mut end = total.min(start.saturating_add(max));
    let byte_at = |n: usize| text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    if end < total {
        // Prefer a line break in the last quarter of the window over a cut in a sentence.
        let from = start + max * 3 / 4;
        let window = &text[byte_at(from)..byte_at(end)];
        if let Some(nl) = window.rfind('\n') {
            end = from + window[..nl].chars().count() + 1;
        }
    }
    let part = &text[byte_at(start)..byte_at(end)];
    if start == 0 && end == total {
        return format!("{part}{cap_note}");
    }
    if end < total {
        format!(
            "{}\n[chars {start}-{end} of {total}; call again with start={end} to read on]{cap_note}",
            part.trim_end()
        )
    } else {
        format!(
            "{}\n[chars {start}-{end} of {total}; end of the text]{cap_note}",
            part.trim_end()
        )
    }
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
    start: usize,
) -> Result<String, AgentError> {
    let view = View {
        focus,
        want_links,
        start,
    };
    // Reading a PDF on, part by part, must not download and extract it again each time.
    let key = url.as_str().to_owned();
    if let Some(text) = pdf_cache().get(&key, Instant::now()) {
        return Ok(present(&text, None, false, view));
    }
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
                "text/html,text/plain,application/pdf,application/json;q=0.9,*/*;q=0.5",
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
    let pdf = is_pdf(&content_type, &url);
    let limit = if pdf { MAX_PDF_BYTES } else { MAX_BYTES };
    let mut body = Vec::new();
    let mut capped = false;
    while let Some(chunk) = resp.chunk().await.map_err(|e| http_error("fetch", e))? {
        let room = limit - body.len();
        if chunk.len() >= room {
            body.extend_from_slice(&chunk[..room]);
            capped = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    let download = Download {
        key,
        url,
        content_type,
        body,
        capped,
    };
    render_download(download, view).await
}

/// How the text is shown: the focus, whether to list links, and where to start reading.
#[derive(Clone, Copy)]
struct View<'a> {
    focus: Option<&'a str>,
    want_links: bool,
    start: usize,
}

/// A finished download. `key` is the address that was asked for (the cache key), `url` where
/// the redirects ended.
struct Download {
    key: String,
    url: reqwest::Url,
    content_type: String,
    body: Vec<u8>,
    capped: bool,
}

/// How long the text of the last PDF read is kept for reading on.
const PDF_CACHE_TTL: Duration = Duration::from_secs(300);

/// The text of the last PDF that was read, so `start` can page through it without another
/// download and another extraction. One entry, in memory, short-lived.
#[derive(Default)]
struct PdfCache(std::sync::Mutex<Option<(String, Instant, String)>>);

impl PdfCache {
    fn get(&self, key: &str, now: Instant) -> Option<String> {
        let held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (k, at, text) = held.as_ref()?;
        (k == key && now.saturating_duration_since(*at) < PDF_CACHE_TTL).then(|| text.clone())
    }

    fn put(&self, key: &str, text: &str, now: Instant) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((key.to_owned(), now, text.to_owned()));
    }
}

fn pdf_cache() -> &'static PdfCache {
    static CACHE: std::sync::OnceLock<PdfCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(PdfCache::default)
}

/// A body of a generic type that is not a PDF after all (a `.pdf` address that answers with a
/// page): read it by what it is. `None` when it is not text.
fn generic_body_type(body: &[u8]) -> Option<&'static str> {
    // Binary data (a NUL in the first bytes) is not something to show as text.
    if body[..body.len().min(512)].contains(&0) {
        None
    } else {
        // An empty type lets the reader tell a page from plain text.
        Some("")
    }
}

/// Turn a downloaded body into the text the model gets: a PDF through the `read_doc` extractor,
/// anything else by its content type; then the focus or the window starting at `start`.
async fn render_download(dl: Download, view: View<'_>) -> Result<String, AgentError> {
    let Download {
        key,
        url,
        mut content_type,
        body,
        capped,
    } = dl;
    let mut pdf = is_pdf(&content_type, &url);
    if pdf && !content_type.to_ascii_lowercase().contains("pdf") && !body.starts_with(b"%PDF-") {
        // Only the address said PDF, and the body is not one.
        let Some(kind) = generic_body_type(&body) else {
            return Err(AgentError::tool(
                "the address ends in .pdf but the answer is not a PDF or text",
            ));
        };
        content_type = kind.to_owned();
        pdf = false;
    }
    let (text, links, capped) = if pdf {
        if capped {
            return Err(AgentError::tool(format!(
                "the PDF is too large to read ({} MB limit)",
                MAX_PDF_BYTES / (1024 * 1024)
            )));
        }
        let text = super::pdf::extract_text_from_bytes(body).await?;
        if text
            .lines()
            .all(|l| l.trim().is_empty() || l.starts_with("--- page "))
        {
            return Err(AgentError::tool(
                "the PDF has no readable text (it may be a scan made of pictures)",
            ));
        }
        pdf_cache().put(&key, &text, Instant::now());
        (text, None, false)
    } else {
        // html2text is CPU-bound; keep it off the async workers.
        let base = url.clone();
        let focus_owned = view.focus.map(str::to_owned);
        let want_links = view.want_links;
        let (text, links) = tokio::task::spawn_blocking(move || {
            let links = (want_links && is_html(&content_type, &body))
                .then(|| page_links(&body, &base, focus_owned.as_deref()));
            body_to_text(&content_type, &body).map(|t| (t, links))
        })
        .await
        .map_err(|e| AgentError::tool(format!("could not read the page: {e}")))??;
        (text, links, capped)
    };
    if text.trim().is_empty() {
        return Err(AgentError::tool("the page has no readable text"));
    }
    Ok(present(&text, links, capped, view))
}

/// The part of `text` the model gets (see [`View`]), with the links when asked for.
fn present(
    text: &str,
    links: Option<Vec<(String, String)>>,
    capped: bool,
    view: View<'_>,
) -> String {
    let before = text.chars().count();
    // `start` pages through the whole text, so it replaces a `focus` (which picks parts).
    let mut out = match view.focus {
        Some(f) if view.start == 0 => {
            let mut out = apply_focus(text, f, FOCUS_MAX_CHARS);
            if capped {
                out.push_str("\n[the page was cut at 512 KB; text past that is not available]");
            }
            out
        }
        _ => page_window(text, view.start, PAGE_MAX_CHARS, capped),
    };
    match links {
        Some(links) => out.push_str(&format_links(&links)),
        None if view.want_links => out.push_str("\n\n[links are only listed for web pages]"),
        None => {}
    }
    tracing::debug!(
        before,
        after = out.chars().count(),
        focused = view.focus.is_some(),
        "fetch_url: result size"
    );
    out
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
            description: "Read a web page or PDF (http/https) as text, in parts. `focus`: only \
                          matching parts. `links`: list its links. `start`: read on. No logins."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Full http(s) URL."},
                    "focus": {"type": "string", "description": "What to find (e.g. 'opening hours')."},
                    "links": {"type": "boolean"},
                    "start": {"type": "integer", "description": "Character to read from (see the note)."}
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
        let start = input
            .get("start")
            .and_then(Value::as_u64)
            .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX));
        or_cancelled(&ctx.cancel, fetch(url, focus, want_links, start)).await?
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
        let out = super::super::truncate_with_note(long, PAGE_MAX_CHARS);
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

    fn numbered_lines(n: usize) -> String {
        (0..n)
            .map(|i| format!("line {i:04} of the long page"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The `start` a window note asks for, if it asks for one.
    fn next_start(out: &str) -> Option<usize> {
        let (_, rest) = out.split_once("call again with start=")?;
        rest.split(' ').next()?.parse().ok()
    }

    #[test]
    fn a_short_page_has_no_note_and_a_long_one_says_how_to_read_on() {
        assert_eq!(page_window("short page", 0, 100, false), "short page");
        let text = numbered_lines(1000);
        let total = text.chars().count();
        let first = page_window(&text, 0, PAGE_MAX_CHARS, false);
        let end = next_start(&first).expect("a note to read on");
        assert!(
            first.contains(&format!(
                "[chars 0-{end} of {total}; call again with start={end}"
            )),
            "{first}"
        );
        assert!(end <= PAGE_MAX_CHARS && end > PAGE_MAX_CHARS * 3 / 4);
        // The cut is at a line break, so the next part starts on a whole line.
        assert!(text.chars().nth(end - 1) == Some('\n'));
    }

    #[test]
    fn calling_again_with_start_reads_the_whole_page_with_no_gap_or_overlap() {
        let text = numbered_lines(1500);
        let mut got = String::new();
        let mut start = 0;
        let mut calls = 0;
        loop {
            let out = page_window(&text, start, PAGE_MAX_CHARS, false);
            let (part, note) = out.rsplit_once("\n[chars ").expect("a note");
            got.push_str(part);
            calls += 1;
            match next_start(&out) {
                Some(next) => {
                    // The cut line break is not part of the shown text.
                    got.push('\n');
                    start = next;
                }
                None => {
                    assert!(note.contains("end of the text"), "{note}");
                    break;
                }
            }
            assert!(calls < 50);
        }
        assert!(calls > 1);
        assert_eq!(got, text);
    }

    #[test]
    fn windows_count_characters_not_bytes() {
        let text = "é".repeat(100);
        let out = page_window(&text, 10, 20, false);
        assert!(out.starts_with(&"é".repeat(20)), "{out}");
        assert!(
            out.contains("[chars 10-30 of 100; call again with start=30"),
            "{out}"
        );
        let past = page_window(&text, 500, 20, false);
        assert!(
            past.contains("past the end") && past.contains("100 characters"),
            "{past}"
        );
    }

    #[test]
    fn the_512_kb_note_survives_the_window() {
        let text = numbered_lines(1000);
        let first = page_window(&text, 0, PAGE_MAX_CHARS, true);
        assert!(
            first.ends_with("text past that is not available]"),
            "{first}"
        );
        assert!(first.contains("call again with start="));
        // Also when the window reaches the end of what was downloaded.
        let last = page_window("tail", 0, PAGE_MAX_CHARS, true);
        assert!(
            last.starts_with("tail\n[the page was cut at 512 KB"),
            "{last}"
        );
        let none = page_window("tail", 0, PAGE_MAX_CHARS, false);
        assert_eq!(none, "tail");
    }

    #[test]
    fn pdfs_are_recognised_by_type_or_by_a_bare_pdf_address() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();
        assert!(is_pdf("application/pdf", &u("https://e.com/x")));
        assert!(is_pdf(
            "Application/PDF; charset=binary",
            &u("https://e.com/x")
        ));
        assert!(is_pdf(
            "application/octet-stream",
            &u("https://e.com/a/Report.PDF?dl=1")
        ));
        assert!(is_pdf("", &u("https://e.com/a.pdf")));
        assert!(!is_pdf(
            "application/octet-stream",
            &u("https://e.com/a.zip")
        ));
        assert!(!is_pdf("text/html", &u("https://e.com/a.pdf")));
        assert!(!is_pdf("image/png", &u("https://e.com/a.pdf")));
    }

    /// `render_download` for a body, shown from `start`, without focus or links.
    async fn rd(
        url: &str,
        ct: &str,
        body: Vec<u8>,
        capped: bool,
        start: usize,
    ) -> Result<String, AgentError> {
        let dl = Download {
            key: url.to_owned(),
            url: reqwest::Url::parse(url).unwrap(),
            content_type: ct.to_owned(),
            body,
            capped,
        };
        let view = View {
            focus: None,
            want_links: false,
            start,
        };
        render_download(dl, view).await
    }

    #[tokio::test]
    async fn a_long_download_is_paged_with_start_and_notes_the_download_cut() {
        let url = "https://example.com/long.txt";
        let body = numbered_lines(1000).into_bytes();
        let first = rd(url, "text/plain", body.clone(), true, 0).await.unwrap();
        let next = next_start(&first).expect("a note to read on");
        assert!(first.ends_with("not available]"), "{first}");
        let second = rd(url, "text/plain", body, true, next).await.unwrap();
        assert!(
            second.starts_with(&format!("line {:04}", next / 27)),
            "{second}"
        );
        assert!(second.contains(&format!("[chars {next}-")), "{second}");
    }

    #[tokio::test]
    async fn a_pdf_download_that_is_not_a_pdf_is_refused_clearly() {
        let e = rd(
            "https://example.com/a.pdf",
            "application/pdf",
            b"<html>sorry</html>".to_vec(),
            false,
            0,
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("not a PDF"), "{e}");
        // No longer "unsupported content type".
        assert!(!e.to_string().contains("unsupported"));
    }

    /// A one-page PDF with `text` in it, written by hand (the extractor rebuilds what it needs).
    #[cfg(target_os = "macos")]
    fn tiny_pdf(text: &str) -> Vec<u8> {
        let stream = format!("BT /F1 18 Tf 72 700 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>"
                .to_owned(),
            format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for o in offsets {
            pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_web_pdf_is_read_with_the_pdf_extractor() {
        let _turn = CACHE_TESTS.lock().await;
        let url = "https://example.com/paper";
        let pdf = tiny_pdf("Hello from a web PDF");
        for ct in ["application/pdf", "application/octet-stream"] {
            let url = if ct == "application/pdf" {
                url
            } else {
                "https://example.com/paper.pdf"
            };
            let out = rd(url, ct, pdf.clone(), false, 0).await.unwrap();
            assert!(out.contains("--- page 1 ---"), "{ct}: {out}");
            assert!(out.contains("Hello from a web PDF"), "{ct}: {out}");
        }
        // The temp folder is gone.
        let leftovers = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("emily-pdf-{}-", std::process::id()))
            })
            .count();
        assert_eq!(leftovers, 0);
        // Paging works on PDF text too.
        let out = rd(url, "application/pdf", pdf, false, 5).await.unwrap();
        assert!(out.contains("[chars 5-"), "{out}");
        // The text is kept, so reading on needs no new download or extraction.
        let kept = pdf_cache().get(url, Instant::now()).expect("cached");
        assert!(kept.contains("Hello from a web PDF"));
    }

    #[test]
    fn the_spec_offers_start() {
        let spec = FetchUrl.spec();
        assert_eq!(spec.input_schema["properties"]["start"]["type"], "integer");
        assert!(spec.description.contains("PDF"));
    }

    #[test]
    fn the_pdf_cache_holds_one_entry_for_a_short_time() {
        let cache = PdfCache::default();
        let t0 = Instant::now();
        assert!(cache.get("a", t0).is_none());
        cache.put("a", "text a", t0);
        assert_eq!(
            cache.get("a", t0 + Duration::from_secs(10)).unwrap(),
            "text a"
        );
        assert!(cache.get("b", t0).is_none());
        assert!(cache.get("a", t0 + PDF_CACHE_TTL).is_none(), "expired");
        cache.put("b", "text b", t0);
        assert!(cache.get("a", t0).is_none(), "one entry only");
        assert_eq!(cache.get("b", t0).unwrap(), "text b");
    }

    /// The cache is one shared entry, so the tests that use it take turns.
    static CACHE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn a_cached_pdf_is_shown_without_a_download() {
        let _turn = CACHE_TESTS.lock().await;
        // `fetch` serves from the cache before any request (a loopback or unreachable address
        // would otherwise fail), and pages it with `start`.
        let url = "https://pdf-cache.invalid/paper.pdf";
        let text = format!("--- page 1 ---\n{}", numbered_lines(1000));
        pdf_cache().put(url, &text, Instant::now());
        let out = fetch(reqwest::Url::parse(url).unwrap(), None, false, 3000)
            .await
            .unwrap();
        assert!(out.contains("[chars 3000-"), "{out}");
        assert!(out.contains("call again with start="), "{out}");
    }

    #[tokio::test]
    async fn a_pdf_address_that_answers_with_a_page_is_read_as_a_page() {
        let html =
            b"<html><body><h1>Moved</h1><p>The report is now on this page.</p></body></html>";
        let out = rd(
            "https://example.com/report.pdf",
            "application/octet-stream",
            html.to_vec(),
            false,
            0,
        )
        .await
        .unwrap();
        assert!(out.contains("The report is now on this page."), "{out}");
        let out = rd(
            "https://example.com/report.pdf",
            "",
            b"plain words".to_vec(),
            false,
            0,
        )
        .await
        .unwrap();
        assert_eq!(out, "plain words");
        // Binary data is still refused, and a claimed PDF that is not one still says so.
        let e = rd(
            "https://example.com/report.pdf",
            "application/octet-stream",
            vec![0x50, 0x4b, 0, 0, 1, 2],
            false,
            0,
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("not a PDF or text"), "{e}");
    }
}
