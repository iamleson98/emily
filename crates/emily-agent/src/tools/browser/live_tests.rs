//! The real thing: a headless Chromium on a throw-away profile, against a fixture web server on
//! loopback that records what it is sent. Never a real website, never a real profile.
//!
//! Run with: `TMPDIR=<some folder> cargo test -p emily-agent live_browser -- --ignored
//! --nocapture`. Needs Google Chrome (or another Chromium) installed.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::driver::{CdpFactory, Guard};
use super::{Browser, IDLE_CLOSE};
use crate::confirm::Resolution;
use crate::testutil::{TempDir, test_ctx};
use crate::tools::{Tool, ToolContext};

const FORM: &str = include_str!("fixtures/form.html");
const COVERED: &str = include_str!("fixtures/covered.html");
const MENU: &str = include_str!("fixtures/menu.html");
const POPUP: &str = include_str!("fixtures/popup.html");
const DYNAMIC: &str = include_str!("fixtures/dynamic.html");
const SNEAKY: &str = include_str!("fixtures/sneaky.html");

/// What the fixture server was asked, in order: `GET /path` or `POST /path body`.
type Requests = Arc<Mutex<Vec<String>>>;

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn handle(mut stream: TcpStream, requests: Requests) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut want = 0usize;
    loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none()
            && let Some(p) = find(&buf, b"\r\n\r\n")
        {
            header_end = Some(p + 4);
            let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            want = p + 4 + len;
        }
        if header_end.is_some() && buf.len() >= want {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let first = text.lines().next().unwrap_or("").to_owned();
    let mut parts = first.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or("/").to_owned(),
    );
    let body = header_end
        .map(|h| String::from_utf8_lossy(&buf[h..]).into_owned())
        .unwrap_or_default();
    if path != "/favicon.ico" {
        requests.lock().unwrap().push(if method == "POST" {
            format!("POST {path} {body}")
        } else {
            format!("GET {path}")
        });
    }
    let route = path.split('?').next().unwrap_or("/");
    let (status, ctype, extra, payload): (u16, &str, &str, Vec<u8>) = match (method, route) {
        ("GET", "/form.html") => (200, "text/html", "", FORM.as_bytes().to_vec()),
        ("GET", "/covered.html") => (200, "text/html", "", COVERED.as_bytes().to_vec()),
        ("GET", "/menu.html") => (200, "text/html", "", MENU.as_bytes().to_vec()),
        ("GET", "/popup.html") => (200, "text/html", "", POPUP.as_bytes().to_vec()),
        ("GET", "/dynamic.html") => (200, "text/html", "", DYNAMIC.as_bytes().to_vec()),
        ("GET", "/sneaky.html") => (200, "text/html", "", SNEAKY.as_bytes().to_vec()),
        ("GET", "/file.zip") => (
            200,
            "application/zip",
            "Content-Disposition: attachment; filename=brochure.zip\r\n",
            b"PK\x03\x04 not really a zip".to_vec(),
        ),
        ("POST", "/reserve") => (
            200,
            "text/html",
            "",
            b"<!doctype html><title>Thanks</title><h1>Table reserved</h1>".to_vec(),
        ),
        ("GET", "/search") => (
            200,
            "text/html",
            "",
            b"<!doctype html><title>Results</title><h1>Search results</h1>".to_vec(),
        ),
        ("GET", "/subscribe") => (
            200,
            "text/html",
            "",
            b"<!doctype html><title>Subscribed</title><h1>Subscribed</h1>".to_vec(),
        ),
        _ => (404, "text/plain", "", b"not found".to_vec()),
    };
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
        payload.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&payload).await;
    let _ = stream.shutdown().await;
}

async fn serve() -> (SocketAddr, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Requests = Arc::default();
    let log = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(handle(stream, Arc::clone(&log)));
        }
    });
    (addr, requests)
}

/// Collects what went wrong, so one run shows every problem.
#[derive(Default)]
struct Report {
    failures: Vec<String>,
}

impl Report {
    fn check(&mut self, ok: bool, what: &str, detail: &str) {
        if ok {
            eprintln!("  ok   {what}");
        } else {
            eprintln!(
                "  FAIL {what}\n       {}",
                detail.replace('\n', "\n       ")
            );
            self.failures.push(what.to_owned());
        }
    }
}

/// The number of the element on the line holding `what` (`textbox "Name"`).
fn id_of(listing: &str, what: &str) -> Option<u32> {
    listing.lines().find_map(|l| {
        let (num, rest) = l.strip_prefix('[')?.split_once("] ")?;
        rest.contains(what).then(|| num.parse().ok()).flatten()
    })
}

struct Rig {
    tool: Browser,
    ctx_base: ToolContext,
    server: Requests,
    base: String,
    _dirs: Vec<TempDir>,
}

impl Rig {
    fn ctx(&self, turn: u64, said: &str) -> ToolContext {
        ToolContext {
            user_turn: turn,
            user_text: Arc::from(said),
            taint: Arc::default(),
            ..self.ctx_base.clone()
        }
    }

    async fn call(&self, ctx: &ToolContext, input: Value) -> String {
        match tokio::time::timeout(Duration::from_secs(60), self.tool.call(input.clone(), ctx))
            .await
        {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => format!("ERROR: {e}"),
            Err(_) => "ERROR: the call took over 60 seconds".to_owned(),
        }
    }

    fn posts(&self) -> Vec<String> {
        self.server
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("POST"))
            .cloned()
            .collect()
    }

    fn requests(&self) -> Vec<String> {
        self.server.lock().unwrap().clone()
    }

    async fn yes(&self, turn: u64) -> Resolution {
        let reg = Arc::clone(self.ctx_base.confirm.as_ref().unwrap());
        reg.hear_question();
        reg.resolve(turn, "yes", None, 0.6, &CancellationToken::new())
            .await
    }

    async fn no(&self, turn: u64) -> Resolution {
        let reg = Arc::clone(self.ctx_base.confirm.as_ref().unwrap());
        reg.hear_question();
        reg.resolve(turn, "no", None, 0.6, &CancellationToken::new())
            .await
    }

    async fn open(&self, ctx: &ToolContext, page: &str) -> String {
        self.call(
            ctx,
            json!({"action": "open", "url": format!("{}/{page}", self.base)}),
        )
        .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts a headless Chromium on a temp profile; needs Google Chrome installed"]
async fn live_browser_against_a_loopback_fixture() {
    let (addr, server) = serve().await;
    let base = format!("http://{addr}");
    let host = addr.to_string();
    let profile = TempDir::new("browser-live-profile");
    let work = TempDir::new("browser-live-work");
    let factory = CdpFactory {
        guard: Guard::allow_local(),
        test_profile: Some((profile.path().join("p"), true)),
    };
    let rig = Rig {
        tool: Browser::with_factory(Box::new(factory), Guard::allow_local(), IDLE_CLOSE),
        ctx_base: test_ctx(work.path()),
        server,
        base,
        _dirs: vec![profile, work],
    };
    let mut report = Report::default();

    // ---- open and look ----------------------------------------------------------------------
    eprintln!("open and look");
    let c = rig.ctx(1, "open the booking page");
    let out = rig.open(&c, "form.html").await;
    report.check(
        out.contains("Opened. Now:") && out.contains("Table booking"),
        "open lists the page",
        &out,
    );
    let (Some(name), Some(guests), Some(pw), Some(reserve), Some(search), Some(go)) = (
        id_of(&out, "textbox \"Name\""),
        id_of(&out, "textbox \"Guests\""),
        id_of(&out, "password \"Password\""),
        id_of(&out, "button \"Reserve\""),
        id_of(&out, "textbox \"Search\""),
        id_of(&out, "button \"Go\""),
    ) else {
        report.check(false, "the form page elements were found", &out);
        panic!("live browser test cannot go on:\n{out}");
    };
    report.check(
        out.contains("(submits form, POST)"),
        "a POST form button says so",
        &out,
    );
    report.check(
        out.contains("(user must type)"),
        "the password field is marked",
        &out,
    );
    report.check(
        out.contains("frame captcha (cannot solve)"),
        "the CAPTCHA box is listed as such",
        &out,
    );
    report.check(
        out.contains("file \"Photo\" (cannot use)"),
        "the file picker is listed as such",
        &out,
    );
    report.check(
        !out.contains("hunter2"),
        "a password value never shows",
        &out,
    );
    report.check(out.contains("= \"2\""), "a field value shows", &out);

    // ---- typing -----------------------------------------------------------------------------
    eprintln!("typing");
    let c = rig.ctx(1, "open the booking page");
    let r = rig
        .call(
            &c,
            json!({"action": "type", "target": name, "text": "Minh"}),
        )
        .await;
    report.check(
        r.contains("it now reads \"Minh\""),
        "typing goes into the field",
        &r,
    );
    let r = rig
        .call(
            &c,
            json!({"action": "type", "target": pw, "text": "hunter2"}),
        )
        .await;
    report.check(
        r.contains("never type passwords"),
        "a password field is refused",
        &r,
    );
    let r = rig
        .call(
            &c,
            json!({"action": "type", "target": name, "text": "4111 1111 1111 1111"}),
        )
        .await;
    report.check(
        r.contains("never type passwords, card numbers"),
        "a card number is refused",
        &r,
    );
    let r = rig
        .call(
            &c,
            json!({"action": "type", "target": name, "text": "Minh Le"}),
        )
        .await;
    report.check(
        r.contains("it now reads \"Minh Le\""),
        "typing again replaces the text",
        &r,
    );
    let r = rig
        .call(
            &c,
            json!({"action": "type", "target": name, "text": "Minh"}),
        )
        .await;
    report.check(
        r.contains("it now reads \"Minh\""),
        "typing again replaces the text (2)",
        &r,
    );
    let _ = guests;

    // ---- a form that sends is staged; nothing is posted before the yes -----------------------
    eprintln!("staging");
    let r = rig
        .call(&c, json!({"action": "click", "target": reserve}))
        .await;
    report.check(
        r.starts_with("Staged for the user's confirmation: Submit the form on")
            && r.contains("Name \"Minh\"")
            && r.contains("by clicking \"Reserve\""),
        "pressing Reserve is staged",
        &r,
    );
    report.check(
        r.contains(&host),
        "the question names the page's host from the browser",
        &r,
    );
    report.check(
        rig.posts().is_empty(),
        "nothing is posted before the yes",
        &format!("{:?}", rig.requests()),
    );
    let resolved = rig.yes(2).await;
    report.check(
        matches!(&resolved, Resolution::Ran(t) if t.contains("submitted the form") && t.contains("the page now shows \"Thanks\"")),
        "after the yes the form is sent and the page said",
        &format!("{resolved:?}"),
    );
    let posts = rig.posts();
    report.check(
        posts.len() == 1 && posts[0].contains("name=Minh") && posts[0].contains("guests=2"),
        "the server got exactly one POST with the typed values",
        &format!("{posts:?}"),
    );

    // ---- a search through a GET form goes at once --------------------------------------------
    eprintln!("search");
    let c = rig.ctx(3, "search for soup");
    // The same page again: the same numbers.
    rig.open(&c, "form.html").await;
    let r = rig
        .call(
            &c,
            json!({"action": "type", "target": search, "text": "soup"}),
        )
        .await;
    report.check(
        r.contains("it now reads \"soup\""),
        "typed into the search box",
        &r,
    );
    let r = rig.call(&c, json!({"action": "click", "target": go})).await;
    report.check(
        r.contains("Clicked") && r.contains("Results"),
        "the one-box GET form goes at once",
        &r,
    );
    report.check(
        rig.requests().iter().any(|q| q == "GET /search?q=soup"),
        "the server saw the search",
        &format!("{:?}", rig.requests()),
    );

    // ---- reading, a link, going back ----------------------------------------------------------
    eprintln!("read, link, back");
    let c = rig.ctx(5, "");
    let out = rig.open(&c, "form.html").await;
    let menu = id_of(&out, "link \"Menu\"");
    report.check(menu.is_some(), "the Menu link is listed", &out);
    let r = rig
        .call(&c, json!({"action": "click", "target": menu.unwrap_or(1)}))
        .await;
    report.check(
        r.contains("\"Menu\"") && r.contains("Now:"),
        "a link is followed",
        &r,
    );
    let r = rig.call(&c, json!({"action": "read"})).await;
    report.check(
        r.contains("Soup of the day") && r.contains("Open late on Fridays"),
        "read gives the page text",
        &r,
    );
    let r = rig
        .call(&c, json!({"action": "read", "text": "Fridays"}))
        .await;
    report.check(r.contains("Fridays"), "read with a focus", &r);
    let r = rig.call(&c, json!({"action": "back"})).await;
    report.check(
        r.contains("Went back.") && r.contains("Table booking"),
        "back returns to the form",
        &r,
    );

    // ---- a risky button is staged and a no drops it --------------------------------------------
    eprintln!("a no");
    let c = rig.ctx(7, "");
    let out = rig.call(&c, json!({"action": "look"})).await;
    if let (Some(email), Some(sub)) = (
        id_of(&out, "textbox \"Email\""),
        id_of(&out, "button \"Subscribe\""),
    ) {
        let r = rig
            .call(
                &c,
                json!({"action": "type", "target": email, "text": "minh@example.org"}),
            )
            .await;
        report.check(r.contains("it now reads"), "an e-mail field takes text", &r);
        let r = rig
            .call(&c, json!({"action": "click", "target": sub}))
            .await;
        report.check(r.starts_with("Staged"), "Subscribe is staged", &r);
        let answer = rig.no(8).await;
        report.check(
            answer == Resolution::Cancelled,
            "a no drops it",
            &format!("{answer:?}"),
        );
        report.check(
            !rig.requests().iter().any(|q| q.contains("/subscribe")),
            "the subscription was never sent",
            &format!("{:?}", rig.requests()),
        );
    } else {
        report.check(false, "the subscribe form is listed", &out);
    }

    // ---- refusals -----------------------------------------------------------------------------
    eprintln!("refusals");
    let c = rig.ctx(9, "");
    let out = rig.call(&c, json!({"action": "look"})).await;
    for (what, needle, expect) in [
        ("click the CAPTCHA", "frame captcha", "CAPTCHA"),
        ("click the file picker", "file \"Photo\"", "picks a file"),
        (
            "click the script link",
            "link \"Run script\"",
            "not a web page",
        ),
    ] {
        match id_of(&out, needle) {
            Some(n) => {
                let r = rig.call(&c, json!({"action": "click", "target": n})).await;
                report.check(r.contains(expect), what, &r);
            }
            None => report.check(false, &format!("{what}: listed"), &out),
        }
    }
    report.check(
        !Arc::clone(rig.ctx_base.confirm.as_ref().unwrap()).has_pending(),
        "nothing refused was staged",
        "",
    );

    // ---- a page dialog is dismissed ------------------------------------------------------------
    eprintln!("dialog");
    if let Some(n) = id_of(&out, "button \"Show more\"") {
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(
            r.contains("hello from the page") && r.contains("dismissed"),
            "an alert is dismissed and reported",
            &r,
        );
    } else {
        report.check(false, "the Show more button is listed", &out);
    }

    // ---- downloads are refused ----------------------------------------------------------------
    eprintln!("download");
    let c = rig.ctx(11, "");
    let out = rig.open(&c, "form.html").await;
    if let Some(n) = id_of(&out, "link \"Download the brochure\"") {
        // The word "Download" makes it a staged click: the yes comes first.
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(
            r.starts_with("Staged") || r.contains("blocked a download"),
            "the download link is staged or blocked",
            &r,
        );
        if r.starts_with("Staged") {
            let answer = rig.yes(12).await;
            report.check(
                matches!(&answer, Resolution::Ran(t) if t.contains("blocked a download")),
                "after the yes the browser still refuses the download",
                &format!("{answer:?}"),
            );
        }
    } else {
        report.check(false, "the download link is listed", &out);
    }

    // ---- an element under an overlay -----------------------------------------------------------
    eprintln!("covered");
    let c = rig.ctx(13, "");
    let out = rig.open(&c, "covered.html").await;
    match (
        id_of(&out, "button \"Next\""),
        id_of(&out, "button \"Accept cookies\""),
    ) {
        (Some(next), Some(cookies)) => {
            let r = rig
                .call(&c, json!({"action": "click", "target": next}))
                .await;
            report.check(
                r.contains("covered by \"Accept cookies\""),
                "a covered button says what covers it",
                &r,
            );
            // "Accept" is a risky word: the cookie button is staged.
            let r = rig
                .call(&c, json!({"action": "click", "target": cookies}))
                .await;
            report.check(r.starts_with("Staged"), "accepting cookies is staged", &r);
            let answer = rig.yes(14).await;
            report.check(
                matches!(answer, Resolution::Ran(_)),
                "the yes clicks it",
                &format!("{answer:?}"),
            );
            let c2 = rig.ctx(15, "");
            let out = rig.call(&c2, json!({"action": "look"})).await;
            let next = id_of(&out, "button \"Next\"").unwrap_or(next);
            let r = rig
                .call(&c2, json!({"action": "click", "target": next}))
                .await;
            report.check(
                r.contains("Next clicked"),
                "the button works once the overlay is gone",
                &r,
            );
        }
        _ => report.check(false, "the covered page elements were found", &out),
    }

    // ---- old numbers ----------------------------------------------------------------------------
    eprintln!("stale");
    let c = rig.ctx(17, "");
    let out = rig.open(&c, "dynamic.html").await;
    match (
        id_of(&out, "button \"Next\""),
        id_of(&out, "button \"Target\""),
    ) {
        (Some(rename), Some(target)) => {
            let r = rig
                .call(&c, json!({"action": "click", "target": rename}))
                .await;
            report.check(
                r.contains("button \"Pay now\""),
                "the page changed a label and the new list shows it",
                &r,
            );
            // The list after that click is fresh: the old name no longer matches.
            let r = rig
                .call(&c, json!({"action": "click", "target": target}))
                .await;
            // The button's new name is judged: "Pay now" is staged (seen in the first run: the
            // click is not made before the yes).
            report.check(
                r.starts_with("Staged") && r.contains("\"Pay now\""),
                "numbers of the fresh list work, and the new label is judged",
                &r,
            );
            // Renumber behind the tool's back: its list is from an older generation.
            let driver = rig.tool.inner.driver().unwrap();
            let _ = driver.snapshot(10_000).await;
            let r = rig
                .call(&c, json!({"action": "click", "target": target}))
                .await;
            report.check(
                r.contains("Nothing was done: that list is out of date"),
                "an old generation is refused and a new list comes back",
                &r,
            );
        }
        _ => report.check(false, "the dynamic page elements were found", &out),
    }

    // ---- one tab only ------------------------------------------------------------------------------
    eprintln!("popups");
    let c = rig.ctx(19, "");
    let out = rig.open(&c, "popup.html").await;
    if let Some(n) = id_of(&out, "link \"Menu in a new tab\"") {
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(
            r.contains("\"Menu\""),
            "a link that wants a new tab opens in this one",
            &r,
        );
    } else {
        report.check(false, "the popup link is listed", &out);
    }
    let out = rig.open(&c, "popup.html").await;
    if let Some(n) = id_of(&out, "button \"Show popup\"") {
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(r.contains("\"Menu\""), "window.open loads in this tab", &r);
    } else {
        report.check(false, "the popup button is listed", &out);
    }

    // ---- links and buttons in disguise, scripts that send, silent presses ---------------------------
    eprintln!("judging what the page hides");
    let c = rig.ctx(23, "");
    let out = rig.open(&c, "form.html").await;
    report.check(
        out.contains("button \"Delete everything\"") && out.contains("button \"Jump to top\""),
        "an <a role=button> and a #link are listed as buttons",
        &out,
    );
    if let Some(n) = id_of(&out, "button \"Delete everything\"") {
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(
            r.starts_with("Staged") && r.contains("Delete everything"),
            "a risky <a role=button> is staged",
            &r,
        );
        let answer = rig.no(24).await;
        report.check(
            answer == Resolution::Cancelled,
            "a no drops it",
            &format!("{answer:?}"),
        );
    }
    let c = rig.ctx(25, "");
    let out = rig.open(&c, "form.html").await;
    let before_posts = rig.posts().len();
    if let Some(n) = id_of(&out, "button \"Quick\"") {
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(
            r.starts_with("Staged for the user's confirmation: Submit the form")
                && r.contains("\"Quick\""),
            "a plain button inside a POST form is judged as sending the form",
            &r,
        );
        let answer = rig.no(26).await;
        report.check(
            answer == Resolution::Cancelled,
            "a no drops it (Quick)",
            &format!("{answer:?}"),
        );
    } else {
        report.check(false, "the Quick button is listed", &out);
    }
    report.check(
        rig.posts().len() == before_posts,
        "nothing was posted",
        &format!("{:?}", rig.requests()),
    );

    // A harmless-looking button whose script posts a form: stopped by the browser, then asked.
    let c = rig.ctx(27, "");
    let out = rig.open(&c, "sneaky.html").await;
    let before_posts = rig.posts().len();
    if let Some(n) = id_of(&out, "button \"Show more\"") {
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(
            r.starts_with("Nothing was sent: that click tried to send a form to 127.0.0.1")
                && r.contains("Staged for the user's confirmation"),
            "a script that posts behind a harmless button is stopped and put to the user",
            &r,
        );
        report.check(
            rig.posts().len() == before_posts,
            "the stopped form never reached the server",
            &format!("{:?}", rig.requests()),
        );
        let answer = rig.yes(28).await;
        report.check(
            matches!(&answer, Resolution::Ran(t) if t.contains("clicked \"Show more\"") && t.contains("Thanks")),
            "after the yes the same click may send",
            &format!("{answer:?}"),
        );
        report.check(
            rig.posts().len() == before_posts + 1,
            "and the server got it",
            &format!("{:?}", rig.requests()),
        );
    } else {
        report.check(false, "the sneaky page's Show more is listed", &out);
    }

    // A press that does nothing is not reported as done.
    let c = rig.ctx(29, "");
    let out = rig.open(&c, "sneaky.html").await;
    if let Some(n) = id_of(&out, "button \"Save draft\"") {
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(r.starts_with("Staged"), "Save draft is staged", &r);
        let answer = rig.yes(30).await;
        report.check(
            matches!(&answer, Resolution::Ran(t) if t.contains("I couldn't do that") && t.contains("nothing was sent")),
            "after the yes a press that did nothing says so",
            &format!("{answer:?}"),
        );
    } else {
        report.check(false, "Save draft is listed", &out);
    }

    // A confirm() the page asks is answered no, and said.
    let c = rig.ctx(31, "");
    let out = rig.open(&c, "sneaky.html").await;
    if let Some(n) = id_of(&out, "button \"Show details\"") {
        let r = rig.call(&c, json!({"action": "click", "target": n})).await;
        report.check(
            r.contains("Really?") && r.contains("dismissed") && !r.contains("confirmed"),
            "a confirm() is not accepted and is reported",
            &r,
        );
    } else {
        report.check(false, "Show details is listed", &out);
    }

    // Typing into a text area with content adds to it.
    if let Some(n) = id_of(&out, "textbox \"Notes\"") {
        let r = rig
            .call(&c, json!({"action": "type", "target": n, "text": " world"}))
            .await;
        report.check(
            r.contains("added to the end") && r.contains("it now reads \"Hello world\""),
            "text is added to a text area that has content",
            &r,
        );
        let out = rig.call(&c, json!({"action": "look"})).await;
        let n = id_of(&out, "textbox \"Notes\"").unwrap_or(n);
        let r = rig
            .call(
                &c,
                json!({"action": "type", "target": n, "text": "Bye", "replace": true}),
            )
            .await;
        report.check(
            r.contains("it now reads \"Bye\""),
            "replace replaces it",
            &r,
        );
    } else {
        report.check(false, "the Notes text area is listed", &out);
    }

    // ---- closing ------------------------------------------------------------------------------------
    eprintln!("close");
    let r = rig.call(&c, json!({"action": "close"})).await;
    report.check(
        r == "Closed the browser window.",
        "close closes the window",
        &r,
    );
    let r = rig.call(&c, json!({"action": "look"})).await;
    report.check(r.contains("not open"), "nothing is open afterwards", &r);

    // ---- the browser itself refuses private pages ------------------------------------------------------
    // The tool's own check lets loopback through here, but the browser's guard is strict: it
    // must still refuse to load the page (this is the check for redirects and links).
    eprintln!("the browser's own guard");
    let profile2 = TempDir::new("browser-live-profile2");
    let factory = CdpFactory {
        guard: Guard::strict(),
        test_profile: Some((profile2.path().join("p"), true)),
    };
    let strict = Browser::with_factory(Box::new(factory), Guard::allow_local(), IDLE_CLOSE);
    let c = rig.ctx(21, "open it");
    let before = rig.requests().len();
    let r = match strict
        .call(
            json!({"action": "open", "url": format!("{}/form.html", rig.base)}),
            &c,
        )
        .await
    {
        Ok(t) => t,
        Err(e) => format!("ERROR: {e}"),
    };
    report.check(
        r.contains("not a public web page"),
        "a local address is blocked inside the browser",
        &r,
    );
    report.check(
        rig.requests().len() == before,
        "the blocked page never reached the server",
        &format!("{:?}", rig.requests()),
    );
    let _ = strict.call(json!({"action": "close"}), &c).await;

    assert!(
        report.failures.is_empty(),
        "live browser test failed: {:#?}",
        report.failures
    );
}
