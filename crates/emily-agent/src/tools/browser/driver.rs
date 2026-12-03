//! The page, as the tool sees it: [`PageDriver`], and [`CdpDriver`], which drives a real
//! Chromium window over the DevTools Protocol.
//!
//! The tool ([`super::Browser`]) and the safety rules ([`super::policy`]) only know the trait,
//! so they are tested with a fake page. Everything that touches the browser is here.
//!
//! Every action is checked against what was listed: the page script gets the number, the
//! generation of the list and the fingerprint (role and name) it showed, and refuses when the
//! page is no longer that. Clicks are real mouse events at the element's position, after
//! checking that nothing else covers it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::process::Child;
use tokio::sync::broadcast;
use tokio::time::Instant;

use super::cdp::{CdpClient, CdpError, CdpEvent};
use super::launch::{self, LaunchOptions};
use super::page_js;
use super::snapshot::{Inspected, RawSnapshot};
use crate::error::AgentError;
use crate::tools::fetch_url::is_blocked_ip;

/// How long one browser command may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// Navigation answers when the page starts to load, which can take a while.
const NAVIGATE_TIMEOUT: Duration = Duration::from_secs(30);
/// The page is settled after this long without new loading.
const QUIET: Duration = Duration::from_millis(400);
/// For typing: nothing is loaded by it, so a short pause is enough.
const QUIET_TYPING: Duration = Duration::from_millis(150);
/// Longest wait after a click, a form or back.
const ACT_CAP: Duration = Duration::from_secs(8);
/// Longest wait after opening an address.
const OPEN_CAP: Duration = Duration::from_secs(15);
/// Largest page source read back.
const MAX_HTML_BYTES: usize = 3 * 1024 * 1024;
/// The same, in characters, cut in the page before it is sent.
const MAX_HTML_CHARS: usize = 1_500_000;

/// One listed element, as an action addresses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    /// The number.
    pub id: u32,
    /// The generation of the list it came from.
    pub generation: u64,
    /// Role and name, as the list showed them.
    pub fp: String,
}

/// Why an action on the page did not happen.
#[derive(Debug)]
pub(crate) enum DriverError {
    /// The page is no longer what was listed.
    Stale,
    /// Something else is on top of the element.
    Covered {
        /// What covers it.
        by: String,
        /// Its number, when it is in the list.
        by_id: Option<u32>,
    },
    /// The page cannot do it; the text says why.
    Failed(String),
    /// The browser failed.
    Other(AgentError),
}

impl From<AgentError> for DriverError {
    fn from(e: AgentError) -> Self {
        Self::Other(e)
    }
}

impl From<CdpError> for DriverError {
    fn from(e: CdpError) -> Self {
        Self::Other(AgentError::tool(e.to_string()))
    }
}

/// What happened while the page settled after an action.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Settled {
    /// It was still loading when the wait ended.
    pub still_loading: bool,
    /// The browser refused a download (its file name or address).
    pub download: Option<String>,
    /// A page dialog was dismissed (its message).
    pub dialog: Option<String>,
    /// No page load, navigation or sending request happened at all while it settled.
    pub silent: bool,
    /// The browser stopped a form from being sent (the host it was going to) because nobody
    /// had said yes to sending.
    pub blocked_send: Option<String>,
    /// The page was served from a private address (the host), so loading it was stopped.
    pub private_ip: Option<String>,
}

/// What typing did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Typed {
    /// What the field holds afterwards.
    pub value: String,
    /// The text was added after what was there (a text area or editable area with content).
    pub appended: bool,
}

/// Where to scroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scroll {
    Down,
    Up,
    Top,
    Bottom,
}

/// What a page does for the tool. Addresses come from the browser itself, never from the page.
#[async_trait]
pub(crate) trait PageDriver: Send + Sync {
    /// Go to an address that was already checked, and wait for the page.
    async fn open(&self, url: &str) -> Result<Settled, AgentError>;
    /// The address of the page now, as the browser reports it.
    async fn location(&self) -> Result<String, AgentError>;
    /// Number the elements of the page; `generation` names this list.
    async fn snapshot(&self, generation: u64) -> Result<RawSnapshot, AgentError>;
    /// Look at one listed element and its form again, without touching them.
    async fn inspect(&self, t: &Target) -> Result<Inspected, DriverError>;
    /// Click it. Unless `approved` (the user said yes to this very step), the browser refuses to
    /// send anything (a request that is not a plain GET page load) while it settles.
    async fn click(&self, t: &Target, approved: bool) -> Result<Settled, DriverError>;
    /// Put text in a field: single-line fields are replaced; a text area or editable area with
    /// content gets the text at its end unless `replace`.
    async fn type_text(&self, t: &Target, text: &str, replace: bool) -> Result<Typed, DriverError>;
    /// Send the form the element is in (see [`PageDriver::click`] for `approved`).
    async fn submit(&self, t: &Target, approved: bool) -> Result<Settled, DriverError>;
    /// Scroll the page.
    async fn scroll(&self, how: Scroll) -> Result<(), AgentError>;
    /// Go back one page.
    async fn back(&self) -> Result<Settled, AgentError>;
    /// The page's HTML.
    async fn page_html(&self) -> Result<String, AgentError>;
    /// Close the browser.
    async fn close(&self);
    /// Whether the browser is still there (and its tab: closing the window ends it).
    fn is_alive(&self) -> bool;
    /// How long ago the user last did something in the window (typed, clicked, navigated), when
    /// that is known.
    async fn idle_for(&self) -> Option<Duration> {
        None
    }
}

/// Starts a [`PageDriver`] (faked in tests).
#[async_trait]
pub(crate) trait DriverFactory: Send + Sync {
    /// Start the browser with one empty tab.
    async fn launch(&self) -> Result<Arc<dyn PageDriver>, AgentError>;
}

// ---------------------------------------------------------------------------------------------
// Which addresses a page may load
// ---------------------------------------------------------------------------------------------

/// Which pages the browser may load: public web addresses only.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Guard {
    allow_local: bool,
}

impl Guard {
    /// Public web only.
    pub(crate) fn strict() -> Self {
        Self { allow_local: false }
    }

    /// Tests only: loopback addresses are allowed (the fixture server of the live test).
    #[cfg(test)]
    pub(crate) fn allow_local() -> Self {
        Self { allow_local: true }
    }

    /// Whether loopback pages are allowed (tests only).
    pub(crate) fn local_allowed(&self) -> bool {
        self.allow_local
    }

    /// Whether a page (document or frame) at `url` may load.
    pub(crate) async fn allows(&self, url: &str) -> bool {
        let Ok(parsed) = reqwest::Url::parse(url) else {
            return false;
        };
        match parsed.scheme() {
            "http" | "https" => {}
            "about" | "data" | "blob" | "chrome-error" => return true,
            _ => return false,
        }
        if self.allow_local {
            return true;
        }
        if super::super::fetch_url::validate_url(url).is_err() {
            return false;
        }
        super::super::fetch_url::resolve_public(&parsed)
            .await
            .is_ok()
    }
}

// ---------------------------------------------------------------------------------------------
// The real thing
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Shared {
    /// The execution context of the isolated world of the current document.
    world: Mutex<Option<i64>>,
    /// A download that was refused since the last action.
    download: Mutex<Option<String>>,
    /// A dialog that was dismissed since the last action.
    dialog: Mutex<Option<String>>,
    /// The user said yes to the step now running: it may send.
    approved: AtomicBool,
    /// A form the browser stopped (its host) since the last action.
    blocked_send: Mutex<Option<String>>,
    /// A page served from a private address (its host) that was stopped.
    private_ip: Mutex<Option<String>>,
    /// The tab was closed.
    dead: AtomicBool,
    /// The last time the page navigated (by anyone).
    activity: Mutex<Option<Instant>>,
}

/// Lets a step send for as long as it lives.
struct Approval<'a>(&'a Shared);

impl<'a> Approval<'a> {
    fn new(shared: &'a Shared, approved: bool) -> Self {
        shared.approved.store(approved, Ordering::SeqCst);
        Self(shared)
    }
}

impl Drop for Approval<'_> {
    fn drop(&mut self) {
        self.0.approved.store(false, Ordering::SeqCst);
    }
}

/// Whether a page load with this HTTP method must be stopped: only plain GETs load on their own.
pub(super) fn send_blocked(method: &str, approved: bool) -> bool {
    !approved && !method.eq_ignore_ascii_case("GET")
}

fn take(slot: &Mutex<Option<String>>) -> Option<String> {
    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// A Chromium window driven over the DevTools Protocol.
pub(crate) struct CdpDriver {
    client: Arc<CdpClient>,
    session: String,
    child: Mutex<Option<Child>>,
    shared: Arc<Shared>,
    pump: tokio::task::JoinHandle<()>,
}

impl Drop for CdpDriver {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

/// Starts the real browser.
pub(crate) struct CdpFactory {
    pub(crate) guard: Guard,
    /// Tests: another profile folder than Emily's, and no window.
    pub(crate) test_profile: Option<(std::path::PathBuf, bool)>,
}

#[async_trait]
impl DriverFactory for CdpFactory {
    async fn launch(&self) -> Result<Arc<dyn PageDriver>, AgentError> {
        let exe = launch::find_browser()?;
        let (profile, headless) = match &self.test_profile {
            Some((p, h)) => (p.clone(), *h),
            None => (launch::default_profile()?, false),
        };
        let driver = CdpDriver::launch(
            LaunchOptions {
                exe,
                profile,
                headless,
            },
            self.guard,
        )
        .await?;
        Ok(Arc::new(driver))
    }
}

fn cdp(e: CdpError) -> AgentError {
    AgentError::tool(e.to_string())
}

fn str_of<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    let mut cur = v;
    for p in path {
        cur = &cur[*p];
    }
    cur.as_str().unwrap_or("")
}

impl CdpDriver {
    /// Start the browser and set up its one tab.
    pub(crate) async fn launch(opts: LaunchOptions, guard: Guard) -> Result<Self, AgentError> {
        let started = launch::launch(&opts).await?;
        let client = match CdpClient::connect(&started.ws_url).await {
            Ok(c) => Arc::new(c),
            Err(e) => {
                // A leftover address must not be tried again.
                let _ = std::fs::remove_file(opts.profile.join("DevToolsActivePort"));
                return Err(cdp(e));
            }
        };
        let rx = client.subscribe();
        let browser = |m: &'static str, p: Value| {
            let client = Arc::clone(&client);
            async move { client.call(m, p, None, COMMAND_TIMEOUT).await.map_err(cdp) }
        };
        let targets = browser("Target.getTargets", json!({})).await?;
        let page = targets["targetInfos"]
            .as_array()
            .and_then(|a| a.iter().find(|t| t["type"] == "page"))
            .map(|t| str_of(t, &["targetId"]).to_owned());
        let target_id = match page {
            Some(id) => id,
            None => {
                let r = browser("Target.createTarget", json!({"url": "about:blank"})).await?;
                str_of(&r, &["targetId"]).to_owned()
            }
        };
        let attached = browser(
            "Target.attachToTarget",
            json!({"targetId": target_id, "flatten": true}),
        )
        .await?;
        let session = str_of(&attached, &["sessionId"]).to_owned();
        if session.is_empty() {
            return Err(AgentError::tool("the browser gave no tab to work in"));
        }
        let shared = Arc::new(Shared::default());
        let pump = tokio::spawn(pump(
            rx,
            Arc::clone(&client),
            session.clone(),
            target_id,
            Arc::clone(&shared),
            guard,
        ));
        let driver = Self {
            client: Arc::clone(&client),
            session,
            child: Mutex::new(started.child),
            shared,
            pump,
        };
        // Downloads are never accepted: the `download` tool asks the user first.
        browser(
            "Browser.setDownloadBehavior",
            json!({"behavior": "deny", "eventsEnabled": true}),
        )
        .await?;
        browser("Target.setDiscoverTargets", json!({"discover": true})).await?;
        for (method, params) in [
            ("Page.enable", json!({})),
            ("Network.enable", json!({})),
            ("Runtime.enable", json!({})),
            // The page counts as focused even when Emily's window is behind another one, so
            // typing and focus work the same in the background.
            (
                "Emulation.setFocusEmulationEnabled",
                json!({"enabled": true}),
            ),
            (
                "Fetch.enable",
                json!({"patterns": [{"urlPattern": "*", "resourceType": "Document"}]}),
            ),
            (
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source": page_js::SINGLE_TAB}),
            ),
        ] {
            driver.cmd_with(method, params, COMMAND_TIMEOUT).await?;
        }
        Ok(driver)
    }

    async fn cmd_with(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, AgentError> {
        self.client
            .call(method, params, Some(&self.session), timeout)
            .await
            .map_err(cdp)
    }

    async fn cmd(&self, method: &str, params: Value) -> Result<Value, AgentError> {
        self.cmd_with(method, params, COMMAND_TIMEOUT).await
    }

    fn forget_world(&self) {
        *self.shared.world.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The isolated world of the current document, made when there is none yet.
    async fn world(&self) -> Result<i64, AgentError> {
        if let Some(id) = *self.shared.world.lock().unwrap_or_else(|e| e.into_inner()) {
            return Ok(id);
        }
        let tree = self.cmd("Page.getFrameTree", json!({})).await?;
        let frame = str_of(&tree, &["frameTree", "frame", "id"]).to_owned();
        let made = self
            .cmd(
                "Page.createIsolatedWorld",
                json!({"frameId": frame, "worldName": "emily"}),
            )
            .await?;
        let id = made["executionContextId"]
            .as_i64()
            .ok_or_else(|| AgentError::tool("the browser made no script world"))?;
        *self.shared.world.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
        Ok(id)
    }

    /// Run an expression in the isolated world and return its value. A page that was replaced
    /// while it ran is tried once more in the new document.
    async fn eval(&self, expression: &str) -> Result<Value, AgentError> {
        let mut last = AgentError::tool("the page did not answer");
        for _ in 0..2 {
            let ctx = self.world().await?;
            let reply = self
                .client
                .call(
                    "Runtime.evaluate",
                    json!({"expression": expression, "contextId": ctx, "returnByValue": true}),
                    Some(&self.session),
                    COMMAND_TIMEOUT,
                )
                .await;
            match reply {
                Ok(v) => {
                    if let Some(ex) = v.get("exceptionDetails") {
                        let text = ex["exception"]["description"]
                            .as_str()
                            .or_else(|| ex["text"].as_str())
                            .unwrap_or("script error");
                        return Err(AgentError::tool(format!("the page script failed: {text}")));
                    }
                    return Ok(v["result"]["value"].clone());
                }
                Err(CdpError::Remote { message, .. })
                    if message.contains("context") || message.contains("Context") =>
                {
                    self.forget_world();
                    last = AgentError::tool(format!("the page changed while I looked: {message}"));
                }
                Err(e) => return Err(cdp(e)),
            }
        }
        Err(last)
    }

    /// Call a function of the page script.
    async fn script(&self, call: &str) -> Result<Value, AgentError> {
        self.eval(&page_js::call(call)).await
    }

    fn call_for(name: &str, t: &Target, extra: &str) -> String {
        let fp = serde_json::to_string(&t.fp).unwrap_or_else(|_| "\"\"".into());
        format!("__emily.{name}({}, {}, {fp}{extra})", t.id, t.generation)
    }

    /// Ask the page script to get an element ready, and return where to press.
    async fn prepare(&self, t: &Target, op: &str, replace: bool) -> Result<Value, DriverError> {
        let v = self
            .script(&Self::call_for(
                "prepare",
                t,
                &format!(", \"{op}\", {replace}"),
            ))
            .await?;
        match v["error"].as_str() {
            None => Ok(v),
            Some("stale") => Err(DriverError::Stale),
            Some("covered") => Err(DriverError::Covered {
                by: v["by"].as_str().unwrap_or("something").to_owned(),
                by_id: v["byId"].as_u64().and_then(|n| u32::try_from(n).ok()),
            }),
            Some("disabled") => Err(DriverError::Failed("that element is switched off".into())),
            Some("hidden") => Err(DriverError::Failed(
                "that element is not visible; scroll, or look again".into(),
            )),
            Some("not_text") => Err(DriverError::Failed("that is not a text field".into())),
            Some("no_form") => Err(DriverError::Failed("that element is not in a form".into())),
            Some(other) => Err(DriverError::Failed(format!("the page refused ({other})"))),
        }
    }

    async fn press(&self, x: f64, y: f64) -> Result<(), AgentError> {
        for (kind, extra) in [
            ("mouseMoved", json!({})),
            ("mousePressed", json!({"button": "left", "clickCount": 1})),
            ("mouseReleased", json!({"button": "left", "clickCount": 1})),
        ] {
            let mut p = json!({"type": kind, "x": x, "y": y});
            if let (Some(p), Some(e)) = (p.as_object_mut(), extra.as_object()) {
                p.extend(e.clone());
            }
            self.cmd("Input.dispatchMouseEvent", p).await?;
        }
        Ok(())
    }

    /// Wait until the page has gone quiet: loading finished and nothing new started for `quiet`.
    async fn settle(
        &self,
        rx: &mut broadcast::Receiver<CdpEvent>,
        cap: Duration,
        quiet: Duration,
    ) -> Settled {
        let end = Instant::now() + cap;
        let mut quiet_from = Instant::now();
        let mut loading: i32 = 0;
        let mut still = false;
        let mut responded = false;
        loop {
            let now = Instant::now();
            if now >= end {
                still = true;
                break;
            }
            let quiet_end = quiet_from + quiet;
            if loading <= 0 && now >= quiet_end {
                break;
            }
            let wake = if loading > 0 { end } else { end.min(quiet_end) };
            match tokio::time::timeout_at(wake, rx.recv()).await {
                Ok(Ok(ev)) => {
                    if ev.session.as_deref() != Some(self.session.as_str()) {
                        continue;
                    }
                    match ev.method.as_str() {
                        "Page.frameStartedLoading" => {
                            loading += 1;
                            quiet_from = Instant::now();
                        }
                        "Page.frameStoppedLoading" => {
                            loading = (loading - 1).max(0);
                            quiet_from = Instant::now();
                        }
                        "Page.frameNavigated" | "Page.navigatedWithinDocument" => {
                            responded = true;
                            quiet_from = Instant::now();
                        }
                        "Network.requestWillBeSent" => {
                            // A page load, or anything that is not a plain GET, is the page
                            // reacting.
                            let sends = ev.params["type"] == "Document"
                                || ev.params["request"]["method"]
                                    .as_str()
                                    .is_some_and(|m| !m.eq_ignore_ascii_case("GET"));
                            responded |= sends;
                            if sends
                                || matches!(
                                    ev.params["type"].as_str(),
                                    Some("Script" | "Stylesheet" | "XHR" | "Fetch")
                                )
                            {
                                quiet_from = Instant::now();
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Err(_) => {}
            }
        }
        let blocked_send = take(&self.shared.blocked_send);
        Settled {
            still_loading: still,
            download: take(&self.shared.download),
            dialog: take(&self.shared.dialog),
            silent: !responded && blocked_send.is_none(),
            blocked_send,
            private_ip: take(&self.shared.private_ip),
        }
    }
}

/// What the browser tells us all the time: requests to check, dialogs, downloads, new tabs.
async fn pump(
    mut rx: broadcast::Receiver<CdpEvent>,
    client: Arc<CdpClient>,
    session: String,
    target_id: String,
    shared: Arc<Shared>,
    guard: Guard,
) {
    loop {
        let ev = match rx.recv().await {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let ours = ev.session.as_deref() == Some(session.as_str());
        match ev.method.as_str() {
            // Every page and frame the browser is about to load is checked first, so a link, a
            // redirect or a form cannot lead to a private or local address.
            "Fetch.requestPaused" if ours => {
                let client = Arc::clone(&client);
                let session = session.clone();
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    let request = str_of(&ev.params, &["requestId"]).to_owned();
                    let url = str_of(&ev.params, &["request", "url"]).to_owned();
                    let method = str_of(&ev.params, &["request", "method"]).to_owned();
                    let approved = shared.approved.load(Ordering::SeqCst);
                    let (verb, params) = if send_blocked(&method, approved) {
                        // Whatever made the page send something (a click, a script, a link that
                        // posts), it is stopped unless the user said yes to this step. Aborted
                        // keeps the page as it is.
                        let host = reqwest::Url::parse(&url)
                            .ok()
                            .and_then(|u| u.host_str().map(str::to_owned))
                            .unwrap_or_default();
                        tracing::warn!("browser: a form was stopped (no yes for sending)");
                        *shared
                            .blocked_send
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(host);
                        (
                            "Fetch.failRequest",
                            json!({"requestId": request, "errorReason": "Aborted"}),
                        )
                    } else if guard.allows(&url).await {
                        ("Fetch.continueRequest", json!({"requestId": request}))
                    } else {
                        tracing::warn!("browser: a page load was blocked (not a public web page)");
                        (
                            "Fetch.failRequest",
                            json!({"requestId": request, "errorReason": "BlockedByClient"}),
                        )
                    };
                    let _ = client
                        .call(verb, params, Some(&session), COMMAND_TIMEOUT)
                        .await;
                });
            }
            // The address the page really came from: a name that was public when checked may
            // point to a private machine now (DNS rebinding).
            "Network.responseReceived"
                if ours
                    && ev.params["type"] == "Document"
                    && !guard.local_allowed()
                    && str_of(&ev.params, &["response", "remoteIPAddress"])
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(is_blocked_ip) =>
            {
                let host = reqwest::Url::parse(str_of(&ev.params, &["response", "url"]))
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                    .unwrap_or_default();
                tracing::warn!("browser: a page came from a private address and was stopped");
                *shared.private_ip.lock().unwrap_or_else(|e| e.into_inner()) = Some(host);
                for (verb, params) in [
                    ("Page.stopLoading", json!({})),
                    ("Page.navigate", json!({"url": "about:blank"})),
                ] {
                    let _ = client
                        .call(verb, params, Some(&session), COMMAND_TIMEOUT)
                        .await;
                }
            }
            "Page.javascriptDialogOpening" if ours => {
                let kind = str_of(&ev.params, &["type"]);
                let message = str_of(&ev.params, &["message"]).to_owned();
                *shared.dialog.lock().unwrap_or_else(|e| e.into_inner()) = Some(message);
                // Leaving a page is allowed; everything else (alert, confirm, prompt) is dismissed.
                let _ = client
                    .call(
                        "Page.handleJavaScriptDialog",
                        json!({"accept": kind == "beforeunload"}),
                        Some(&session),
                        COMMAND_TIMEOUT,
                    )
                    .await;
            }
            "Page.frameNavigated" if ours && ev.params["frame"].get("parentId").is_none() => {
                *shared.world.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *shared.activity.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
            "Page.navigatedWithinDocument" if ours => {
                *shared.activity.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
            // The user closed the window (or its tab): there is nothing to drive any more.
            "Target.targetDestroyed" if str_of(&ev.params, &["targetId"]) == target_id => {
                shared.dead.store(true, Ordering::SeqCst);
            }
            "Target.detachedFromTarget" if str_of(&ev.params, &["sessionId"]) == session => {
                shared.dead.store(true, Ordering::SeqCst);
            }
            "Browser.downloadWillBegin" => {
                let name = str_of(&ev.params, &["suggestedFilename"]);
                let url = str_of(&ev.params, &["url"]);
                let shown = if name.is_empty() { url } else { name };
                *shared.download.lock().unwrap_or_else(|e| e.into_inner()) = Some(shown.to_owned());
            }
            // A page opened another tab: there is only one, so it is closed, and its address is
            // loaded in ours when it is a public web page.
            "Target.targetCreated" => {
                let info = &ev.params["targetInfo"];
                let id = str_of(info, &["targetId"]).to_owned();
                if info["type"] == "page" && id != target_id {
                    let url = str_of(info, &["url"]).to_owned();
                    let _ = client
                        .call(
                            "Target.closeTarget",
                            json!({"targetId": id}),
                            None,
                            COMMAND_TIMEOUT,
                        )
                        .await;
                    if url.starts_with("http") && guard.allows(&url).await {
                        let _ = client
                            .call(
                                "Page.navigate",
                                json!({"url": url}),
                                Some(&session),
                                NAVIGATE_TIMEOUT,
                            )
                            .await;
                    }
                }
            }
            _ => {}
        }
    }
}

/// A short text for a navigation error of the browser.
fn navigation_failure(error: &str) -> String {
    let e = error.trim_start_matches("net::");
    match e {
        "ERR_BLOCKED_BY_CLIENT" => {
            "that address is not a public web page (private, local or not http), so it is not \
             allowed"
                .to_owned()
        }
        "ERR_NAME_NOT_RESOLVED" => "that web address does not exist".to_owned(),
        "ERR_INTERNET_DISCONNECTED" => "there is no internet connection".to_owned(),
        "ERR_CONNECTION_REFUSED" | "ERR_CONNECTION_TIMED_OUT" | "ERR_CONNECTION_RESET" => {
            "that site did not answer".to_owned()
        }
        other => format!("the page did not load ({other})"),
    }
}

#[async_trait]
impl PageDriver for CdpDriver {
    async fn open(&self, url: &str) -> Result<Settled, AgentError> {
        let mut rx = self.client.subscribe();
        let r = self
            .cmd_with("Page.navigate", json!({"url": url}), NAVIGATE_TIMEOUT)
            .await?;
        if let Some(err) = r["errorText"].as_str() {
            return Err(AgentError::tool(navigation_failure(err)));
        }
        self.forget_world();
        let settled = self.settle(&mut rx, OPEN_CAP, QUIET).await;
        let _ = self.cmd("Page.bringToFront", json!({})).await;
        Ok(settled)
    }

    async fn location(&self) -> Result<String, AgentError> {
        let h = self.cmd("Page.getNavigationHistory", json!({})).await?;
        let at = h["currentIndex"].as_u64().unwrap_or(0) as usize;
        Ok(h["entries"][at]["url"].as_str().unwrap_or("").to_owned())
    }

    async fn snapshot(&self, generation: u64) -> Result<RawSnapshot, AgentError> {
        let v = self
            .script(&format!("__emily.snapshot({generation})"))
            .await?;
        serde_json::from_value(v)
            .map_err(|e| AgentError::tool(format!("could not read the page: {e}")))
    }

    async fn inspect(&self, t: &Target) -> Result<Inspected, DriverError> {
        let v = self.script(&Self::call_for("inspect", t, "")).await?;
        if v["error"] == "stale" {
            return Err(DriverError::Stale);
        }
        serde_json::from_value(v).map_err(|e| {
            DriverError::Other(AgentError::tool(format!("could not read the page: {e}")))
        })
    }

    async fn click(&self, t: &Target, approved: bool) -> Result<Settled, DriverError> {
        let mut rx = self.client.subscribe();
        let _approval = Approval::new(&self.shared, approved);
        let p = self.prepare(t, "click", false).await?;
        let (x, y) = (
            p["x"].as_f64().unwrap_or(0.0),
            p["y"].as_f64().unwrap_or(0.0),
        );
        self.press(x, y).await?;
        Ok(self.settle(&mut rx, ACT_CAP, QUIET).await)
    }

    async fn type_text(&self, t: &Target, text: &str, replace: bool) -> Result<Typed, DriverError> {
        let mut rx = self.client.subscribe();
        let _approval = Approval::new(&self.shared, false);
        let p = self.prepare(t, "type", replace).await?;
        self.cmd("Input.insertText", json!({"text": text})).await?;
        let _ = self.settle(&mut rx, ACT_CAP, QUIET_TYPING).await;
        let appended = p["appended"].as_bool().unwrap_or(false);
        let v = self.script(&Self::call_for("value", t, "")).await?;
        if v["error"] == "stale" {
            // The page redrew the field while typing: the text went in, but it cannot be read
            // back through the old number.
            return Ok(Typed {
                value: String::new(),
                appended,
            });
        }
        Ok(Typed {
            value: v["value"].as_str().unwrap_or("").to_owned(),
            appended,
        })
    }

    async fn submit(&self, t: &Target, approved: bool) -> Result<Settled, DriverError> {
        let mut rx = self.client.subscribe();
        let _approval = Approval::new(&self.shared, approved);
        let p = self.prepare(t, "submit", false).await?;
        if let (Some(x), Some(y)) = (p["x"].as_f64(), p["y"].as_f64()) {
            self.press(x, y).await?;
        }
        Ok(self.settle(&mut rx, ACT_CAP, QUIET).await)
    }

    async fn scroll(&self, how: Scroll) -> Result<(), AgentError> {
        let how = match how {
            Scroll::Down => "down",
            Scroll::Up => "up",
            Scroll::Top => "top",
            Scroll::Bottom => "bottom",
        };
        self.script(&format!("__emily.scroll(\"{how}\")")).await?;
        Ok(())
    }

    async fn back(&self) -> Result<Settled, AgentError> {
        let h = self.cmd("Page.getNavigationHistory", json!({})).await?;
        let at = h["currentIndex"].as_u64().unwrap_or(0) as usize;
        let Some(prev) = at.checked_sub(1).and_then(|i| h["entries"].get(i)) else {
            return Err(AgentError::tool("there is no earlier page to go back to"));
        };
        let mut rx = self.client.subscribe();
        self.cmd(
            "Page.navigateToHistoryEntry",
            json!({"entryId": prev["id"]}),
        )
        .await?;
        self.forget_world();
        Ok(self.settle(&mut rx, ACT_CAP, QUIET).await)
    }

    async fn page_html(&self) -> Result<String, AgentError> {
        // Cut in the page, so a huge page is never sent whole.
        let v = self
            .eval(&format!(
                "String(document.documentElement.outerHTML).slice(0, {MAX_HTML_CHARS})"
            ))
            .await?;
        let mut html = v.as_str().unwrap_or("").to_owned();
        if html.len() > MAX_HTML_BYTES {
            let mut cut = MAX_HTML_BYTES;
            while !html.is_char_boundary(cut) {
                cut -= 1;
            }
            html.truncate(cut);
        }
        Ok(html)
    }

    async fn close(&self) {
        let _ = self
            .client
            .call("Browser.close", json!({}), None, Duration::from_secs(3))
            .await;
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child
            && tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .is_err()
        {
            let _ = child.start_kill();
        }
        self.pump.abort();
    }

    fn is_alive(&self) -> bool {
        !self.client.is_closed() && !self.shared.dead.load(Ordering::SeqCst)
    }

    async fn idle_for(&self) -> Option<Duration> {
        let navigated = self
            .shared
            .activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|t| t.elapsed());
        // Keys and mouse presses in the window, noted by a small script in the page itself.
        let typed = self
            .client
            .call(
                "Runtime.evaluate",
                json!({"expression": "Date.now() - (window.__emilyInput || 0)", "returnByValue": true}),
                Some(&self.session),
                Duration::from_secs(3),
            )
            .await
            .ok()
            .and_then(|v| v["result"]["value"].as_f64())
            .filter(|ms| *ms >= 0.0)
            .map(|ms| Duration::from_millis(ms as u64));
        match (navigated, typed) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_public_web_pages_may_load() {
        let g = Guard::strict();
        for url in [
            "http://127.0.0.1/",
            "http://127.0.0.1:8080/x",
            "http://localhost/",
            "http://10.0.0.1/",
            "http://192.168.1.1/admin",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/",
            "http://2130706433/",
            "file:///etc/passwd",
            "ftp://example.com/",
            "chrome://settings",
            "view-source:https://example.com/",
            "not a url",
        ] {
            assert!(!g.allows(url).await, "{url}");
        }
        for url in [
            "about:blank",
            "data:text/html,hi",
            "blob:https://a.com/x",
            "chrome-error://chromewebdata/",
        ] {
            assert!(g.allows(url).await, "{url}");
        }
        // Tests only: loopback for the fixture server; the rest of the rules stay.
        let local = Guard::allow_local();
        assert!(local.allows("http://127.0.0.1:8080/").await);
        assert!(!local.allows("file:///etc/passwd").await);
    }

    #[test]
    fn navigation_errors_are_said_plainly() {
        assert!(navigation_failure("net::ERR_BLOCKED_BY_CLIENT").contains("not a public web page"));
        assert!(navigation_failure("net::ERR_NAME_NOT_RESOLVED").contains("does not exist"));
        assert!(navigation_failure("net::ERR_SOMETHING").contains("ERR_SOMETHING"));
    }

    #[test]
    fn calls_carry_numbers_and_a_quoted_fingerprint() {
        let t = Target {
            id: 4,
            generation: 9,
            fp: "button|say \"hi\"".into(),
        };
        assert_eq!(
            CdpDriver::call_for("prepare", &t, ", \"click\""),
            r#"__emily.prepare(4, 9, "button|say \"hi\"", "click")"#
        );
    }

    // ---- the pump, against a fake browser ----------------------------------------------------

    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    /// Run [`pump`] against a fake browser that sends `events` (all for tab "S1" / target "T1")
    /// once the client says go. Returns what the pump sent back (once `expect` commands arrived
    /// or a second passed) and the shared state.
    async fn pump_rig(
        events: Vec<Value>,
        guard: Guard,
        approved: bool,
        expect: usize,
    ) -> (Arc<Shared>, Vec<Value>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received: Arc<Mutex<Vec<Value>>> = Arc::default();
        let log = Arc::clone(&received);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                let id = v["id"].clone();
                let go = v["method"] == "Test.go";
                if !go {
                    log.lock().unwrap().push(v);
                }
                ws.send(Message::text(json!({"id": id, "result": {}}).to_string()))
                    .await
                    .unwrap();
                if go {
                    for e in &events {
                        ws.send(Message::text(e.to_string())).await.unwrap();
                    }
                }
            }
        });
        let client = Arc::new(
            CdpClient::connect(&format!("ws://127.0.0.1:{port}/devtools/browser/x"))
                .await
                .unwrap(),
        );
        let shared = Arc::new(Shared::default());
        shared.approved.store(approved, Ordering::SeqCst);
        let rx = client.subscribe();
        let task = tokio::spawn(pump(
            rx,
            Arc::clone(&client),
            "S1".into(),
            "T1".into(),
            Arc::clone(&shared),
            guard,
        ));
        client
            .call("Test.go", json!({}), None, Duration::from_secs(5))
            .await
            .unwrap();
        for _ in 0..100 {
            if received.lock().unwrap().len() >= expect {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Let anything that was going to be sent be sent.
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        let got = received.lock().unwrap().clone();
        (shared, got)
    }

    fn paused(method: &str, url: &str) -> Value {
        json!({"method": "Fetch.requestPaused", "sessionId": "S1", "params": {
            "requestId": "r1", "request": {"url": url, "method": method}, "resourceType": "Document"}})
    }

    #[test]
    fn only_plain_gets_load_without_a_yes() {
        assert!(!send_blocked("GET", false));
        assert!(!send_blocked("get", false));
        for m in ["POST", "PUT", "PATCH", "DELETE", "post"] {
            assert!(send_blocked(m, false), "{m}");
            assert!(!send_blocked(m, true), "{m} with a yes");
        }
    }

    #[tokio::test]
    async fn a_page_load_that_sends_is_stopped_unless_the_user_said_yes() {
        // No yes: the POST is aborted (the page stays), and the host is remembered.
        let (shared, got) = pump_rig(
            vec![paused("POST", "http://shop.example/pay")],
            Guard::allow_local(),
            false,
            1,
        )
        .await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0]["method"], "Fetch.failRequest");
        assert_eq!(got[0]["params"]["requestId"], "r1");
        assert_eq!(got[0]["params"]["errorReason"], "Aborted");
        assert_eq!(got[0]["sessionId"], "S1");
        assert_eq!(take(&shared.blocked_send).as_deref(), Some("shop.example"));
        // With the yes: it goes on.
        let (shared, got) = pump_rig(
            vec![paused("POST", "http://shop.example/pay")],
            Guard::allow_local(),
            true,
            1,
        )
        .await;
        assert_eq!(got[0]["method"], "Fetch.continueRequest");
        assert!(take(&shared.blocked_send).is_none());
        // A plain GET goes on without one.
        let (_, got) = pump_rig(
            vec![paused("GET", "http://shop.example/list")],
            Guard::allow_local(),
            false,
            1,
        )
        .await;
        assert_eq!(got[0]["method"], "Fetch.continueRequest");
        // A GET to a private address is still refused, with a yes or not.
        let (_, got) = pump_rig(
            vec![paused("GET", "http://192.168.1.1/admin")],
            Guard::strict(),
            true,
            1,
        )
        .await;
        assert_eq!(got[0]["method"], "Fetch.failRequest");
        assert_eq!(got[0]["params"]["errorReason"], "BlockedByClient");
    }

    #[tokio::test]
    async fn closing_the_tab_or_the_window_marks_the_driver_dead() {
        let (shared, _) = pump_rig(
            vec![json!({"method": "Target.targetDestroyed", "params": {"targetId": "T1"}})],
            Guard::strict(),
            false,
            0,
        )
        .await;
        assert!(shared.dead.load(Ordering::SeqCst));
        let (shared, _) = pump_rig(
            vec![json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "S1"}})],
            Guard::strict(),
            false,
            0,
        )
        .await;
        assert!(shared.dead.load(Ordering::SeqCst));
        // Another tab going away is not ours.
        let (shared, _) = pump_rig(
            vec![
                json!({"method": "Target.targetDestroyed", "params": {"targetId": "T2"}}),
                json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "S2"}}),
            ],
            Guard::strict(),
            false,
            0,
        )
        .await;
        assert!(!shared.dead.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_page_that_really_came_from_a_private_address_is_stopped() {
        let response = |ip: &str| {
            json!({"method": "Network.responseReceived", "sessionId": "S1", "params": {
                "type": "Document", "response": {"url": "http://rebind.example/x", "remoteIPAddress": ip}}})
        };
        let (shared, got) = pump_rig(vec![response("10.1.2.3")], Guard::strict(), false, 2).await;
        let methods: Vec<&str> = got.iter().map(|g| g["method"].as_str().unwrap()).collect();
        assert_eq!(methods, ["Page.stopLoading", "Page.navigate"]);
        assert_eq!(got[1]["params"]["url"], "about:blank");
        assert_eq!(take(&shared.private_ip).as_deref(), Some("rebind.example"));
        for ip in ["127.0.0.1", "[::1]", "169.254.169.254", "192.168.0.7"] {
            let (shared, got) = pump_rig(vec![response(ip)], Guard::strict(), false, 2).await;
            assert_eq!(got.len(), 2, "{ip}: {got:?}");
            assert!(take(&shared.private_ip).is_some(), "{ip}");
        }
        // A public address is fine.
        let (shared, got) =
            pump_rig(vec![response("93.184.216.34")], Guard::strict(), false, 0).await;
        assert!(got.is_empty() && take(&shared.private_ip).is_none());
    }
}
