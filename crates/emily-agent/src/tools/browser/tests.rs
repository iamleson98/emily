//! The tool, run against a fake page: what is staged, what is refused, what is checked again
//! after the yes, and when the window closes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::driver::{
    DriverError, DriverFactory, Guard, PageDriver, Scroll, Settled, Target, Typed,
};
use super::snapshot::{ElemFacts, FieldFacts, FormFacts, Inspected, RawSnapshot};
use super::{Browser, IDLE_CLOSE};
use crate::confirm::Resolution;
use crate::error::AgentError;
use crate::testutil::{TempDir, test_ctx};
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext};

// ---------------------------------------------------------------------------------------------
// A fake page
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Page {
    url: String,
    title: String,
    elems: Vec<ElemFacts>,
    forms: Vec<FormFacts>,
    html: String,
}

#[derive(Default)]
struct FakeState {
    page: Page,
    pages: HashMap<String, Page>,
    cur_gen: u64,
    log: Vec<String>,
    posts: Vec<String>,
    alive: bool,
    covers: HashMap<u32, String>,
    goes: HashMap<u32, String>,
    downloads: HashMap<u32, String>,
    launches: u32,
    /// Whether each click or submit was made with the user's yes.
    approvals: Vec<bool>,
    /// Presses that do nothing at all, and the dialog the page showed.
    silent: HashMap<u32, Option<String>>,
    /// Presses that try to send a form to this host.
    blocked_send: HashMap<u32, String>,
    idle_for: Option<Duration>,
}

struct FakeDriver(Mutex<FakeState>);

impl FakeDriver {
    fn st(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.0.lock().unwrap()
    }

    fn log(&self) -> Vec<String> {
        self.st().log.clone()
    }

    fn posts(&self) -> Vec<String> {
        self.st().posts.clone()
    }

    /// Everything done to the page itself (not the looking).
    fn acts(&self) -> Vec<String> {
        self.log()
            .into_iter()
            .filter(|l| ["click", "type", "submit"].iter().any(|p| l.starts_with(p)))
            .collect()
    }

    fn navigate(st: &mut FakeState, url: &str) {
        st.page = st.pages.get(url).cloned().unwrap_or_else(|| Page {
            url: url.to_owned(),
            ..Page::default()
        });
        // The old numbers belong to a page that is gone.
        st.cur_gen = 0;
    }

    fn check(st: &FakeState, t: &Target) -> Result<usize, DriverError> {
        if t.generation != st.cur_gen {
            return Err(DriverError::Stale);
        }
        let at = st
            .page
            .elems
            .iter()
            .position(|e| e.id == t.id)
            .ok_or(DriverError::Stale)?;
        if st.page.elems[at].fp != t.fp {
            return Err(DriverError::Stale);
        }
        Ok(at)
    }

    fn post(st: &mut FakeState, form: usize) {
        let f = &st.page.forms[form];
        let fields: Vec<String> = f
            .fields
            .iter()
            .map(|x| format!("{}={}", x.label, x.value))
            .collect();
        let line = format!(
            "{} {} {}",
            f.method.to_uppercase(),
            f.host,
            fields.join("&")
        );
        st.posts.push(line);
    }
}

#[async_trait]
impl PageDriver for FakeDriver {
    async fn open(&self, url: &str) -> Result<Settled, AgentError> {
        let mut st = self.st();
        st.log.push(format!("open {url}"));
        Self::navigate(&mut st, url);
        Ok(Settled::default())
    }

    async fn location(&self) -> Result<String, AgentError> {
        Ok(self.st().page.url.clone())
    }

    async fn snapshot(&self, generation: u64) -> Result<RawSnapshot, AgentError> {
        let mut st = self.st();
        st.cur_gen = generation;
        st.log.push(format!("snapshot {generation}"));
        Ok(RawSnapshot {
            generation,
            title: st.page.title.clone(),
            elements: st.page.elems.clone(),
            forms: st.page.forms.clone(),
        })
    }

    async fn inspect(&self, t: &Target) -> Result<Inspected, DriverError> {
        let st = self.st();
        let at = Self::check(&st, t)?;
        let elem = st.page.elems[at].clone();
        let form = elem.form.and_then(|i| st.page.forms.get(i)).cloned();
        Ok(Inspected { elem, form })
    }

    async fn click(&self, t: &Target, approved: bool) -> Result<Settled, DriverError> {
        let mut st = self.st();
        let at = Self::check(&st, t)?;
        if let Some(by) = st.covers.get(&t.id) {
            return Err(DriverError::Covered {
                by: by.clone(),
                by_id: Some(1),
            });
        }
        if !approved && let Some(host) = st.blocked_send.get(&t.id).cloned() {
            st.log.push(format!("stopped {}", t.id));
            st.approvals.push(approved);
            return Ok(Settled {
                blocked_send: Some(host),
                ..Settled::default()
            });
        }
        st.log.push(format!("click {}", t.id));
        st.approvals.push(approved);
        let elem = st.page.elems[at].clone();
        if elem.submit
            && let Some(f) = elem.form
        {
            Self::post(&mut st, f);
        }
        if let Some(host) = st.blocked_send.get(&t.id).cloned() {
            st.posts.push(format!("POST {host}"));
        }
        if let Some(url) = st.goes.get(&t.id).cloned() {
            Self::navigate(&mut st, &url);
        }
        if let Some(dialog) = st.silent.get(&t.id).cloned() {
            return Ok(Settled {
                silent: true,
                dialog,
                ..Settled::default()
            });
        }
        Ok(Settled {
            download: st.downloads.get(&t.id).cloned(),
            ..Settled::default()
        })
    }

    async fn type_text(&self, t: &Target, text: &str, replace: bool) -> Result<Typed, DriverError> {
        let mut st = self.st();
        let at = Self::check(&st, t)?;
        st.log.push(format!("type {} {text}", t.id));
        let name = st.page.elems[at].name.clone();
        let old = st.page.elems[at].value.clone();
        let appended = st.page.elems[at].tag == "textarea" && !replace && !old.is_empty();
        let value = if appended {
            format!("{old}{text}")
        } else {
            text.to_owned()
        };
        st.page.elems[at].value = value.clone();
        for f in &mut st.page.forms {
            for field in f.fields.iter_mut().filter(|x| x.label == name) {
                field.value = value.clone();
            }
        }
        Ok(Typed { value, appended })
    }

    async fn submit(&self, t: &Target, approved: bool) -> Result<Settled, DriverError> {
        let mut st = self.st();
        let at = Self::check(&st, t)?;
        st.log.push(format!("submit {}", t.id));
        st.approvals.push(approved);
        let Some(f) = st.page.elems[at].form else {
            return Err(DriverError::Failed("that element is not in a form".into()));
        };
        Self::post(&mut st, f);
        Ok(Settled::default())
    }

    async fn scroll(&self, how: Scroll) -> Result<(), AgentError> {
        self.st().log.push(format!("scroll {how:?}"));
        Ok(())
    }

    async fn back(&self) -> Result<Settled, AgentError> {
        self.st().log.push("back".into());
        Ok(Settled::default())
    }

    async fn page_html(&self) -> Result<String, AgentError> {
        Ok(self.st().page.html.clone())
    }

    async fn close(&self) {
        let mut st = self.st();
        st.log.push("close".into());
        st.alive = false;
    }

    fn is_alive(&self) -> bool {
        self.st().alive
    }

    async fn idle_for(&self) -> Option<Duration> {
        self.st().idle_for
    }
}

struct FakeFactory(Arc<FakeDriver>);

#[async_trait]
impl DriverFactory for FakeFactory {
    async fn launch(&self) -> Result<Arc<dyn PageDriver>, AgentError> {
        let mut st = self.0.st();
        st.alive = true;
        st.launches += 1;
        drop(st);
        Ok(Arc::clone(&self.0) as Arc<dyn PageDriver>)
    }
}

fn elem(role: &str, name: &str) -> ElemFacts {
    ElemFacts {
        role: role.into(),
        name: name.into(),
        fp: format!("{role}|{}", name.to_lowercase()),
        in_view: true,
        ..ElemFacts::default()
    }
}

fn field(label: &str, ftype: &str, value: &str) -> FieldFacts {
    FieldFacts {
        label: label.into(),
        ftype: ftype.into(),
        value: value.into(),
        vh: value.len().to_string(),
    }
}

const BOOKING: &str = "https://example.com/book";

/// A booking page: a link, a POST form (name, guests, password), a GET search form, and the things
/// that are refused.
fn booking() -> Page {
    let mut elems = vec![
        ElemFacts {
            href: Some("https://example.com/menu".into()),
            ..elem("link", "Menu")
        },
        ElemFacts {
            form: Some(0),
            required: true,
            input_type: "text".into(),
            ..elem("textbox", "Name")
        },
        ElemFacts {
            form: Some(0),
            value: "2".into(),
            input_type: "text".into(),
            ..elem("textbox", "Guests")
        },
        ElemFacts {
            form: Some(0),
            input_type: "password".into(),
            ..elem("password", "Password")
        },
        ElemFacts {
            form: Some(0),
            submit: true,
            ..elem("button", "Reserve")
        },
        ElemFacts {
            form: Some(1),
            input_type: "search".into(),
            ..elem("textbox", "Search")
        },
        ElemFacts {
            form: Some(1),
            submit: true,
            ..elem("button", "Go")
        },
        elem("button", "Say hello"),
        elem("button", ""),
        ElemFacts {
            captcha: true,
            ..elem("frame", "")
        },
        elem("file", "Photo"),
        ElemFacts {
            href: Some("javascript:alert(1)".into()),
            ..elem("link", "Run script")
        },
        ElemFacts {
            input_type: "text".into(),
            ..elem("textbox", "Card number")
        },
        ElemFacts {
            href: Some("https://example.com/brochure.zip".into()),
            download: true,
            ..elem("link", "Brochure")
        },
        elem("button", "Next"),
        elem("button", "Sign up"),
        // A plain button inside the POST form: it can send it with a script.
        ElemFacts {
            form: Some(0),
            ..elem("button", "Quick")
        },
        ElemFacts {
            href: Some("https://example.com/book-now".into()),
            ..elem("link", "Book a table")
        },
        ElemFacts {
            tag: "textarea".into(),
            value: "Hello".into(),
            ..elem("textbox", "Notes")
        },
        ElemFacts {
            ar: "tab".into(),
            ..elem("button", "Overview")
        },
    ];
    for (i, e) in elems.iter_mut().enumerate() {
        e.id = u32::try_from(i + 1).unwrap();
    }
    Page {
        url: BOOKING.into(),
        title: "Table booking".into(),
        elems,
        forms: vec![
            FormFacts {
                method: "post".into(),
                host: "example.com".into(),
                fields: vec![
                    field("Name", "text", ""),
                    field("Guests", "text", "2"),
                    field("Password", "password", ""),
                ],
                hidden: 1,
                submitter: "Reserve".into(),
                captcha: false,
            },
            FormFacts {
                method: "get".into(),
                host: "example.com".into(),
                fields: vec![field("Search", "search", "")],
                hidden: 0,
                submitter: "Go".into(),
                captcha: false,
            },
        ],
        html: "<html><body><h1>Table booking</h1><p>Open late on Fridays.</p></body></html>".into(),
    }
}

// Numbers on the booking page.
const MENU: u32 = 1;
const NAME: u32 = 2;
const GUESTS: u32 = 3;
const PASSWORD: u32 = 4;
const RESERVE: u32 = 5;
const SEARCH: u32 = 6;
const HELLO: u32 = 8;
const NONAME: u32 = 9;
const CAPTCHA: u32 = 10;
const FILE: u32 = 11;
const SCRIPT_LINK: u32 = 12;
const CARD: u32 = 13;
const BROCHURE: u32 = 14;
const NEXT: u32 = 15;
const SIGNUP: u32 = 16;
const QUICK: u32 = 17;
const BOOKLINK: u32 = 18;
const NOTES: u32 = 19;
const TAB: u32 = 20;

// ---------------------------------------------------------------------------------------------
// The rig
// ---------------------------------------------------------------------------------------------

struct Rig {
    tool: Browser,
    driver: Arc<FakeDriver>,
    base: ToolContext,
    _dir: TempDir,
}

impl Rig {
    fn new() -> Self {
        Self::with_guard(Guard::allow_local())
    }

    fn with_guard(guard: Guard) -> Self {
        let dir = TempDir::new("browser-tool");
        let driver = Arc::new(FakeDriver(Mutex::new(FakeState {
            page: booking(),
            ..FakeState::default()
        })));
        {
            let mut st = driver.st();
            st.pages.insert(BOOKING.into(), booking());
            st.pages.insert(
                "https://example.com/thanks".into(),
                Page {
                    url: "https://example.com/thanks".into(),
                    title: "Thanks".into(),
                    elems: vec![ElemFacts {
                        id: 1,
                        ..elem("link", "Home")
                    }],
                    ..Page::default()
                },
            );
            st.pages.insert(
                "https://example.com/menu".into(),
                Page {
                    url: "https://example.com/menu".into(),
                    title: "Menu".into(),
                    ..Page::default()
                },
            );
        }
        let tool = Browser::with_factory(
            Box::new(FakeFactory(Arc::clone(&driver))),
            guard,
            IDLE_CLOSE,
        );
        let base = test_ctx(dir.path());
        Self {
            tool,
            driver,
            base,
            _dir: dir,
        }
    }

    /// The context of user turn `turn` (a fresh taint record, the same confirmation registry).
    fn ctx(&self, turn: u64, said: &str) -> ToolContext {
        ToolContext {
            user_turn: turn,
            user_text: Arc::from(said),
            taint: Arc::default(),
            ..self.base.clone()
        }
    }

    async fn run(&self, ctx: &ToolContext, input: Value) -> Result<String, AgentError> {
        self.tool.call(input, ctx).await
    }

    async fn ok(&self, ctx: &ToolContext, input: Value) -> String {
        self.run(ctx, input).await.unwrap()
    }

    /// Open the booking page in turn `turn`.
    async fn open_booking(&self, ctx: &ToolContext) -> String {
        self.ok(ctx, json!({"action": "open", "url": BOOKING}))
            .await
    }

    fn registry(&self) -> Arc<crate::confirm::ConfirmRegistry> {
        Arc::clone(self.base.confirm.as_ref().unwrap())
    }

    /// The user's yes, in the turn after the question.
    async fn yes(&self, turn: u64) -> Resolution {
        let reg = self.registry();
        reg.hear_question();
        reg.resolve(turn, "yes", None, 0.6, &CancellationToken::new())
            .await
    }
}

fn err_text(r: Result<String, AgentError>) -> String {
    r.unwrap_err().to_string()
}

// ---------------------------------------------------------------------------------------------
// Looking
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn open_lists_the_numbered_elements_as_untrusted_text() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "open the booking page");
    let out = rig.open_booking(&ctx).await;
    // The agent wraps untrusted results itself: the tool must not wrap them a second time.
    assert!(
        out.starts_with("Opened. Now: example.com/book — \"Table booking\"\n"),
        "{out}"
    );
    assert!(!out.contains("untrusted_content"), "{out}");
    for line in [
        "[1] link \"Menu\"",
        "[2] textbox \"Name\" (required)",
        "[3] textbox \"Guests\" = \"2\"",
        "[4] password \"Password\" (user must type)",
        "[5] button \"Reserve\" (submits form, POST)",
        "[7] button \"Go\" (submits form, GET)",
        "[10] frame captcha (cannot solve)",
        "[11] file \"Photo\" (cannot use)",
    ] {
        assert!(out.contains(line), "{line}\n{out}");
    }
    assert_eq!(rig.driver.st().launches, 1);
    assert!(rig.tool.untrusted());
    assert!(!rig.tool.sensitive());
    assert!(!rig.tool.untrusted_for(&json!({"action": "close"})));
    assert!(rig.tool.untrusted_for(&json!({"action": "look"})));
}

#[tokio::test]
async fn look_before_open_says_the_window_is_not_open() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    let e = err_text(rig.run(&ctx, json!({"action": "look"})).await);
    assert!(
        e.contains("not open") && e.contains("open with a url"),
        "{e}"
    );
    assert_eq!(
        rig.driver.st().launches,
        0,
        "looking does not start the browser"
    );
}

#[tokio::test]
async fn look_can_filter_and_keeps_the_page_numbers() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig.ok(&ctx, json!({"action": "look", "text": "res"})).await;
    assert!(out.contains("[5] button \"Reserve\""), "{out}");
    assert!(!out.contains("Menu"), "{out}");
}

#[tokio::test]
async fn read_gives_page_text_and_can_focus() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig.ok(&ctx, json!({"action": "read"})).await;
    assert!(
        out.contains("Text of example.com/book:") && out.contains("Open late on Fridays"),
        "{out}"
    );
    let out = rig
        .ok(&ctx, json!({"action": "read", "text": "Fridays"}))
        .await;
    assert!(out.contains("Fridays"), "{out}");
}

#[tokio::test]
async fn secret_looking_values_never_reach_the_model() {
    let rig = Rig::new();
    {
        let mut st = rig.driver.st();
        st.page.elems[usize::try_from(CARD - 1).unwrap()].value = "4111111111111111".into();
        st.page.elems[usize::try_from(PASSWORD - 1).unwrap()].value = "hunter2".into();
    }
    let ctx = rig.ctx(1, "");
    let out = rig.open_booking(&ctx).await;
    assert!(!out.contains("4111") && !out.contains("hunter2"), "{out}");
    assert!(out.contains("[13] textbox \"Card number\""), "{out}");
}

// ---------------------------------------------------------------------------------------------
// Steps that run at once
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn plain_steps_run_without_asking_and_say_what_happened() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": NAME, "text": "Minh"}),
        )
        .await;
    assert!(
        out.contains("Typed into [2] \"Name\": it now reads \"Minh\". Now: example.com/book"),
        "{out}"
    );
    // A search through a GET form with one box goes at once.
    rig.ok(
        &ctx,
        json!({"action": "type", "target": SEARCH, "text": "soup"}),
    )
    .await;
    let out = rig
        .ok(&ctx, json!({"action": "submit", "target": SEARCH}))
        .await;
    assert!(out.contains("Sent the form of [6]"), "{out}");
    assert_eq!(rig.driver.posts(), ["GET example.com Search=soup"]);
    // An ordinary button and a link.
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NEXT}))
        .await;
    assert!(out.contains("Clicked [15] \"Next\". Now:"), "{out}");
    rig.ok(&ctx, json!({"action": "click", "target": MENU}))
        .await;
    assert!(!rig.registry().has_pending());
    assert_eq!(
        rig.driver.acts(),
        [
            format!("type {NAME} Minh"),
            format!("type {SEARCH} soup"),
            format!("submit {SEARCH}"),
            format!("click {NEXT}"),
            format!("click {MENU}"),
        ]
    );
}

#[tokio::test]
async fn a_covered_element_names_what_covers_it_and_nothing_is_clicked() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    rig.driver.st().covers.insert(NEXT, "Accept cookies".into());
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NEXT}))
        .await;
    assert!(
        out.contains("Nothing was done") && out.contains("covered by \"Accept cookies\" [1]"),
        "{out}"
    );
    assert!(rig.driver.acts().is_empty());
}

#[tokio::test]
async fn a_refused_download_is_reported_with_the_download_tool() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    rig.driver
        .st()
        .downloads
        .insert(BROCHURE, "brochure.zip".into());
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": BROCHURE}))
        .await;
    assert!(
        out.contains("blocked a download (brochure.zip)") && out.contains("`download` tool"),
        "{out}"
    );
    assert!(out.contains("example.com/brochure.zip"), "{out}");
}

#[tokio::test]
async fn scroll_back_and_close() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "scroll", "text": "bottom"}))
        .await;
    assert!(out.contains("Scrolled. Now:"), "{out}");
    assert!(
        err_text(
            rig.run(&ctx, json!({"action": "scroll", "text": "sideways"}))
                .await
        )
        .contains("down, up, top or bottom")
    );
    let out = rig.ok(&ctx, json!({"action": "back"})).await;
    assert!(out.contains("Went back."), "{out}");
    assert_eq!(
        rig.ok(&ctx, json!({"action": "close"})).await,
        "Closed the browser window."
    );
    assert!(rig.driver.log().contains(&"close".to_string()));
    assert_eq!(
        rig.ok(&ctx, json!({"action": "close"})).await,
        "The browser window was not open."
    );
    assert!(err_text(rig.run(&ctx, json!({"action": "look"})).await).contains("not open"));
    // Opening again starts a new window.
    rig.open_booking(&ctx).await;
    assert_eq!(rig.driver.st().launches, 2);
}

// ---------------------------------------------------------------------------------------------
// What is refused, whatever anyone says
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn passwords_cards_captchas_files_and_script_links_are_refused_and_never_staged() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "my password is hunter2, type it");
    rig.open_booking(&ctx).await;
    for (what, input) in [
        (
            "password",
            json!({"action": "type", "target": PASSWORD, "text": "hunter2"}),
        ),
        (
            "card field",
            json!({"action": "type", "target": CARD, "text": "my card"}),
        ),
        (
            "card number",
            json!({"action": "type", "target": NAME, "text": "4111 1111 1111 1111"}),
        ),
        (
            "click password",
            json!({"action": "click", "target": PASSWORD}),
        ),
        ("captcha", json!({"action": "click", "target": CAPTCHA})),
        ("file", json!({"action": "click", "target": FILE})),
        (
            "script link",
            json!({"action": "click", "target": SCRIPT_LINK}),
        ),
        (
            "type into a button",
            json!({"action": "type", "target": NEXT, "text": "x"}),
        ),
    ] {
        let e = err_text(rig.run(&ctx, input).await);
        assert!(!e.is_empty(), "{what}");
        assert!(!rig.registry().has_pending(), "{what} was staged");
    }
    let e = err_text(
        rig.run(
            &ctx,
            json!({"action": "type", "target": PASSWORD, "text": "x"}),
        )
        .await,
    );
    assert!(e.contains("never type passwords"), "{e}");
    let e = err_text(
        rig.run(&ctx, json!({"action": "click", "target": CAPTCHA}))
            .await,
    );
    assert!(e.contains("CAPTCHA"), "{e}");
    assert!(rig.driver.acts().is_empty(), "{:?}", rig.driver.acts());
}

#[tokio::test]
async fn text_with_line_breaks_or_nothing_is_not_typed() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    for text in ["a\nb", "tab\there", "\r"] {
        let e = err_text(
            rig.run(
                &ctx,
                json!({"action": "type", "target": NAME, "text": text}),
            )
            .await,
        );
        assert!(e.contains("line breaks"), "{e}");
    }
    assert!(
        err_text(
            rig.run(&ctx, json!({"action": "type", "target": NAME}))
                .await
        )
        .contains("needs `text`")
    );
    assert!(
        err_text(
            rig.run(
                &ctx,
                json!({"action": "type", "target": NAME, "text": "x".repeat(2001)})
            )
            .await
        )
        .contains("too long")
    );
    assert!(rig.driver.acts().is_empty());
}

#[tokio::test]
async fn private_and_local_addresses_are_not_opened() {
    let rig = Rig::with_guard(Guard::strict());
    let ctx = rig.ctx(1, "open it");
    for url in [
        "http://127.0.0.1/",
        "http://localhost:8080/admin",
        "http://192.168.1.1/",
        "http://10.0.0.5/x",
        "http://169.254.169.254/latest/meta-data",
        "http://[::1]/",
        "file:///etc/passwd",
        "ftp://example.com/",
        "javascript:alert(1)",
    ] {
        let e = err_text(rig.run(&ctx, json!({"action": "open", "url": url})).await);
        assert!(
            e.contains("private or local")
                || e.contains("only http")
                || e.contains("not a valid web address"),
            "{url}: {e}"
        );
    }
    assert_eq!(rig.driver.st().launches, 0, "the browser never started");
}

// ---------------------------------------------------------------------------------------------
// Steps that are staged
// ---------------------------------------------------------------------------------------------

/// Fill in the booking form and press Reserve in turn 1: the step is staged.
async fn stage_the_reservation(rig: &Rig) -> String {
    let ctx = rig.ctx(1, "book a table for Minh");
    rig.open_booking(&ctx).await;
    rig.ok(
        &ctx,
        json!({"action": "type", "target": NAME, "text": "Minh"}),
    )
    .await;
    rig.ok(&ctx, json!({"action": "click", "target": RESERVE}))
        .await
}

#[tokio::test]
async fn a_form_that_sends_is_staged_and_nothing_is_posted_before_the_yes() {
    let rig = Rig::new();
    let out = stage_the_reservation(&rig).await;
    assert!(out.starts_with("Staged for the user's confirmation: Submit the form on example.com with Name \"Minh\", Guests \"2\", by clicking \"Reserve\""), "{out}");
    assert!(out.contains("do not say it is done"), "{out}");
    assert!(rig.driver.posts().is_empty(), "posted before the yes");
    assert!(!rig.driver.acts().iter().any(|a| a.starts_with("click")));
    assert_eq!(
        rig.registry().question().unwrap(),
        "Emily needs your OK: Submit the form on example.com with Name \"Minh\", Guests \"2\", by clicking \"Reserve\". Say yes to go ahead, or no."
    );
    // The yes: it is sent, and the reply is built from what happened.
    rig.driver
        .st()
        .goes
        .insert(RESERVE, "https://example.com/thanks".into());
    match rig.yes(2).await {
        Resolution::Ran(text) => assert_eq!(
            text,
            "Done: submitted the form on example.com; the page now shows \"Thanks\"."
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        rig.driver.posts(),
        ["POST example.com Name=Minh&Guests=2&Password="]
    );
}

#[tokio::test]
async fn the_submit_action_stages_the_same_form() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "submit", "target": NAME}))
        .await;
    assert!(
        out.contains("Submit the form on example.com") && out.contains("by clicking \"Reserve\""),
        "{out}"
    );
    assert!(rig.driver.posts().is_empty());
}

#[tokio::test]
async fn a_no_drops_the_step() {
    let rig = Rig::new();
    stage_the_reservation(&rig).await;
    let reg = rig.registry();
    reg.hear_question();
    let out = reg
        .resolve(2, "no", None, 0.6, &CancellationToken::new())
        .await;
    assert_eq!(out, Resolution::Cancelled);
    assert!(rig.driver.posts().is_empty());
}

#[tokio::test]
async fn risky_and_unlabelled_buttons_are_staged() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NONAME}))
        .await;
    assert!(
        out.contains(
            "Staged for the user's confirmation: Click a button with no name on example.com"
        ),
        "{out}"
    );
    let ctx = rig.ctx(3, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": SIGNUP}))
        .await;
    assert!(
        out.contains("Staged for the user's confirmation: Click \"Sign up\" on example.com"),
        "{out}"
    );
    // A button outside a form that is not a harmless one (search, next, more, tabs) is staged
    // too, whatever it says.
    let ctx = rig.ctx(5, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": HELLO}))
        .await;
    assert!(
        out.contains("Staged for the user's confirmation: Click \"Say hello\" on example.com"),
        "{out}"
    );
    // The harmless ones run, and with no yes the browser is told not to send anything.
    let ctx = rig.ctx(7, "");
    rig.open_booking(&ctx).await;
    for id in [NEXT, TAB] {
        let out = rig.ok(&ctx, json!({"action": "click", "target": id})).await;
        assert!(out.starts_with("Clicked"), "{out}");
    }
    assert_eq!(
        rig.driver.acts(),
        [format!("click {NEXT}"), format!("click {TAB}")]
    );
    assert_eq!(rig.driver.st().approvals, [false, false]);
}

#[tokio::test]
async fn only_one_step_can_wait_per_turn() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    rig.ok(&ctx, json!({"action": "click", "target": NONAME}))
        .await;
    let e = err_text(
        rig.run(&ctx, json!({"action": "click", "target": RESERVE}))
            .await,
    );
    assert!(e.contains("only one browser step can wait"), "{e}");
    assert_eq!(rig.registry().descriptions().len(), 1);
    // A new turn may stage again.
    let ctx = rig.ctx(3, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": RESERVE}))
        .await;
    assert!(out.starts_with("Staged"), "{out}");
}

#[tokio::test]
async fn staged_text_is_read_back_and_long_text_is_refused() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    // A button that says "Save" in a field is not what stages typing; use the private-read rule.
    ctx.note_taint_from("clipboard_read", Source::Private);
    let long = "x".repeat(201);
    let e = err_text(
        rig.run(
            &ctx,
            json!({"action": "type", "target": NAME, "text": long}),
        )
        .await,
    );
    assert!(e.contains("too long to read back"), "{e}");
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": NAME, "text": "Minh"}),
        )
        .await;
    assert!(
        out.contains(
            "Type \"Minh\" into \"Name\" on example.com (asking because I just read your clipboard)"
        ),
        "{out}"
    );
    assert!(rig.driver.acts().is_empty());
}

// ---------------------------------------------------------------------------------------------
// After the yes: is it still what the user was told about?
// ---------------------------------------------------------------------------------------------

async fn answer_after_change(change: impl FnOnce(&mut FakeState)) -> (Resolution, Vec<String>) {
    let rig = Rig::new();
    stage_the_reservation(&rig).await;
    change(&mut rig.driver.st());
    let out = rig.yes(2).await;
    (out, rig.driver.posts())
}

#[tokio::test]
async fn if_the_page_changed_before_the_yes_nothing_is_done() {
    let changed = "I couldn't do that: the page changed, so I did not do it.";
    // The address changed (the page redirected).
    let (out, posts) = answer_after_change(|st| {
        st.page.url = "https://evil.example/book".into();
    })
    .await;
    assert_eq!(out, Resolution::Ran(changed.into()));
    assert!(posts.is_empty());
    // The form now sends somewhere else.
    let (out, posts) =
        answer_after_change(|st| st.page.forms[0].host = "evil.example".into()).await;
    assert_eq!(out, Resolution::Ran(changed.into()));
    assert!(posts.is_empty());
    // A field changed.
    let (out, posts) =
        answer_after_change(|st| st.page.forms[0].fields[1].value = "200".into()).await;
    assert_eq!(out, Resolution::Ran(changed.into()));
    assert!(posts.is_empty());
    // The button changed its name.
    let (out, posts) = answer_after_change(|st| {
        st.page.elems[usize::try_from(RESERVE - 1).unwrap()].fp = "button|pay now".into();
    })
    .await;
    assert_eq!(out, Resolution::Ran(changed.into()));
    assert!(posts.is_empty());
    // The page was replaced (the numbers belong to a page that is gone).
    let (out, posts) = answer_after_change(|st| st.cur_gen = 0).await;
    assert_eq!(out, Resolution::Ran(changed.into()));
    assert!(posts.is_empty());
}

#[tokio::test]
async fn if_the_window_was_closed_before_the_yes_nothing_is_done() {
    let (out, posts) = answer_after_change(|st| st.alive = false).await;
    assert_eq!(
        out,
        Resolution::Ran(
            "I couldn't do that: the browser window was closed, so I did not do it.".into()
        )
    );
    assert!(posts.is_empty());
}

#[tokio::test]
async fn a_refusal_holds_even_after_a_yes() {
    // The field the user was asked about turned into a password field.
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    ctx.note_taint_from("messages_read", Source::Outside);
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": NAME, "text": "Minh"}),
        )
        .await;
    assert!(out.starts_with("Staged"), "{out}");
    rig.driver.st().page.elems[usize::try_from(NAME - 1).unwrap()].ac = "current-password".into();
    match rig.yes(2).await {
        Resolution::Ran(t) => assert!(t.contains("never type passwords"), "{t}"),
        other => panic!("{other:?}"),
    }
    assert!(rig.driver.acts().is_empty());
}

#[tokio::test]
async fn a_staged_download_click_reports_the_refused_download() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    ctx.note_taint_from("messages_read", Source::Outside);
    rig.driver
        .st()
        .downloads
        .insert(NEXT, "brochure.zip".into());
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NEXT}))
        .await;
    assert!(out.starts_with("Staged"), "{out}");
    match rig.yes(2).await {
        Resolution::Ran(t) => assert!(t.contains("blocked a download (brochure.zip)"), "{t}"),
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Old numbers
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn numbers_from_an_old_list_do_nothing_and_the_new_list_comes_back() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    // The page moves on without a new look (a redirect after a click).
    rig.driver
        .st()
        .goes
        .insert(MENU, "https://example.com/menu".into());
    rig.ok(&ctx, json!({"action": "click", "target": MENU}))
        .await;
    // That click listed the new page, so the old number [2] is a different thing now, or absent.
    let e = err_text(
        rig.run(&ctx, json!({"action": "click", "target": NAME}))
            .await,
    );
    assert!(e.contains("no element [2]"), "{e}");
    // A page that changed under a list: the address differs from the one listed.
    rig.open_booking(&ctx).await;
    rig.driver.st().page.url = "https://example.com/other".into();
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NEXT}))
        .await;
    assert!(
        out.contains("Nothing was done: that list is out of date"),
        "{out}"
    );
    assert!(out.contains("Now: example.com/other"), "{out}");
    assert!(
        !rig.driver
            .acts()
            .iter()
            .any(|a| a == &format!("click {NEXT}"))
    );
    // A button whose name changed under the same number.
    rig.open_booking(&ctx).await;
    rig.driver.st().page.elems[usize::try_from(NEXT - 1).unwrap()].fp = "button|pay".into();
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NEXT}))
        .await;
    assert!(out.contains("list is out of date"), "{out}");
    assert!(
        !rig.driver
            .acts()
            .iter()
            .any(|a| a == &format!("click {NEXT}"))
    );
    // A number nobody listed, and nothing listed at all.
    assert!(
        err_text(
            rig.run(&ctx, json!({"action": "click", "target": 99}))
                .await
        )
        .contains("no element [99]")
    );
    assert!(err_text(rig.run(&ctx, json!({"action": "click"})).await).contains("needs `target`"));
}

#[tokio::test]
async fn a_click_before_any_look_asks_for_one() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.driver.st().alive = true;
    let e = err_text(rig.run(&ctx, json!({"action": "click", "target": 1})).await);
    assert!(e.contains("not open"), "{e}");
}

// ---------------------------------------------------------------------------------------------
// Private text and other sources
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn after_private_text_typing_is_staged_unless_the_user_said_it() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "type Minh in the name box");
    rig.open_booking(&ctx).await;
    ctx.note_taint_from("clipboard_read", Source::Private);
    // The user said "Minh": it goes.
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": NAME, "text": "Minh"}),
        )
        .await;
    assert!(out.contains("Typed into [2]"), "{out}");
    // Something the user did not say: staged, with the reason.
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": GUESTS, "text": "five"}),
        )
        .await;
    assert!(out.contains("Type \"five\" into \"Guests\" on example.com (asking because I just read your clipboard)"), "{out}");
    assert_eq!(rig.driver.acts(), [format!("type {NAME} Minh")]);
}

#[tokio::test]
async fn after_private_text_opening_an_address_is_staged_unless_the_user_said_it() {
    let rig = Rig::new();
    // The user did not say the address.
    let ctx = rig.ctx(1, "open that");
    ctx.note_taint_from("notes_read", Source::Private);
    let out = rig
        .ok(
            &ctx,
            json!({"action": "open", "url": "https://other.example/path?a=1"}),
        )
        .await;
    assert!(
        out.contains(
            "Open other.example/path in Emily's browser (asking because I just read your notes)"
        ),
        "{out}"
    );
    assert!(rig.driver.log().is_empty(), "nothing was opened");
    match rig.yes(2).await {
        Resolution::Ran(t) => assert!(t.starts_with("Done: opened other.example/path;"), "{t}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.driver.log()[0], "open https://other.example/path?a=1");
    // The user said it: opened at once.
    let rig = Rig::new();
    let ctx = rig.ctx(1, "open other.example/path");
    ctx.note_taint_from("notes_read", Source::Private);
    let out = rig
        .ok(
            &ctx,
            json!({"action": "open", "url": "https://other.example/path"}),
        )
        .await;
    assert!(out.contains("Opened. Now:"), "{out}");
    // The setting that lets web tools through.
    let rig = Rig::new();
    let mut cfg = (*rig.base.config).clone();
    cfg.agent.web_asks_after_private = false;
    let mut ctx = rig.ctx(1, "open that");
    ctx.config = Arc::new(cfg);
    ctx.note_taint_from("notes_read", Source::Private);
    let out = rig
        .ok(
            &ctx,
            json!({"action": "open", "url": "https://other.example/path"}),
        )
        .await;
    assert!(out.contains("Opened. Now:"), "{out}");
}

#[tokio::test]
async fn reading_mail_or_messages_stages_buttons_and_typing_but_not_links_and_web_reads_do_not() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    // Other web tools in the same turn change nothing.
    ctx.note_taint_from("fetch_url", Source::Outside);
    ctx.note_taint_from("web_search", Source::Outside);
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": NAME, "text": "Minh"}),
        )
        .await;
    assert!(out.contains("Typed into"), "{out}");
    // Mail was read: a link still goes, a plain button and typing are staged.
    ctx.note_taint_from("messages_read", Source::Outside);
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": MENU}))
        .await;
    assert!(out.contains("Clicked [1]"), "{out}");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NEXT}))
        .await;
    assert!(
        out.contains("Click \"Next\" on example.com (asking because I just read a message)"),
        "{out}"
    );
    assert_eq!(rig.driver.acts().len(), 2, "{:?}", rig.driver.acts());
    // Taint of the turns before counts too.
    let rig = Rig::new();
    let mut ctx = rig.ctx(1, "");
    ctx.prior_taint = Arc::new(vec!["messages_read".to_owned()]);
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NEXT}))
        .await;
    assert!(out.starts_with("Staged"), "{out}");
}

#[tokio::test]
async fn without_a_registry_a_step_that_needs_a_yes_is_an_error() {
    let rig = Rig::new();
    let mut ctx = rig.ctx(1, "");
    ctx.confirm = None;
    rig.open_booking(&ctx).await;
    let e = err_text(
        rig.run(&ctx, json!({"action": "click", "target": RESERVE}))
            .await,
    );
    assert!(e.contains("needs the user's confirmation"), "{e}");
    assert!(rig.driver.posts().is_empty());
    // Looking still works.
    rig.ok(&ctx, json!({"action": "look"})).await;
}

// ---------------------------------------------------------------------------------------------
// The window's life
// ---------------------------------------------------------------------------------------------

async fn let_tasks_run() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_window_closes_after_five_idle_minutes_and_use_keeps_it_open() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    assert!(rig.driver.is_alive());
    tokio::time::advance(Duration::from_secs(4 * 60 + 59)).await;
    let_tasks_run().await;
    assert!(rig.driver.is_alive(), "still within five minutes");
    // A call counts as use.
    rig.ok(&ctx, json!({"action": "look"})).await;
    tokio::time::advance(Duration::from_secs(4 * 60 + 59)).await;
    let_tasks_run().await;
    assert!(rig.driver.is_alive(), "the look restarted the clock");
    tokio::time::advance(Duration::from_secs(3)).await;
    let_tasks_run().await;
    assert!(!rig.driver.is_alive(), "closed when idle");
    assert!(rig.driver.log().contains(&"close".to_string()));
    let e = err_text(rig.run(&ctx, json!({"action": "look"})).await);
    assert!(e.contains("not open") || e.contains("was closed"), "{e}");
    // Opening again starts a new window with its own watchdog.
    rig.open_booking(&ctx).await;
    assert!(rig.driver.is_alive());
    tokio::time::advance(Duration::from_secs(5 * 60 + 1)).await;
    let_tasks_run().await;
    assert!(!rig.driver.is_alive());
    assert_eq!(rig.driver.st().launches, 2);
}

#[tokio::test]
async fn resetting_the_session_closes_the_window() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    rig.tool.reset_session();
    let_tasks_run().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!rig.driver.is_alive());
    assert!(err_text(rig.run(&ctx, json!({"action": "look"})).await).contains("not open"));
}

#[tokio::test]
async fn a_window_that_died_is_reported_and_reopened() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    rig.driver.st().alive = false;
    let e = err_text(rig.run(&ctx, json!({"action": "look"})).await);
    assert!(e.contains("was closed"), "{e}");
    rig.open_booking(&ctx).await;
    assert_eq!(rig.driver.st().launches, 2);
}

// ---------------------------------------------------------------------------------------------
// The tool's own description
// ---------------------------------------------------------------------------------------------

#[test]
fn the_spec_is_small_and_names_every_action() {
    let spec = Browser::new().spec();
    assert_eq!(spec.name, "browser");
    let chars = spec.name.len() + spec.description.len() + spec.input_schema.to_string().len();
    assert!(chars <= 1300, "{chars}");
    for action in [
        "open", "look", "click", "type", "submit", "scroll", "back", "read", "close",
    ] {
        assert!(
            spec.input_schema
                .to_string()
                .contains(&format!("\"{action}\"")),
            "{action}"
        );
    }
    for want in [
        "not signed in",
        "valid only for the latest list",
        "staged",
        "passwords",
    ] {
        assert!(spec.description.contains(want), "{want}");
    }
}

#[test]
fn the_question_names_at_most_six_fields_and_where_the_form_sends() {
    use super::{Op, describe};
    let fields: Vec<FieldFacts> = (1..=9)
        .map(|i| field(&format!("F{i}"), "text", &format!("v{i}")))
        .collect();
    let ins = Inspected {
        elem: ElemFacts {
            submit: true,
            ..elem("button", "Send it")
        },
        form: Some(FormFacts {
            method: "post".into(),
            host: "other.com".into(),
            fields,
            submitter: "Send it".into(),
            ..FormFacts::default()
        }),
    };
    let q = describe(&Op::Submit, &ins, "shop.example", false);
    assert_eq!(
        q,
        "Submit the form on shop.example with F1 \"v1\", F2 \"v2\", F3 \"v3\", F4 \"v4\", F5 \"v5\", F6 \"v6\" and 3 more, by clicking \"Send it\" (sends to other.com)"
    );
    // The same host with or without www is the same place.
    let q = describe(&Op::Submit, &ins, "www.other.com", false);
    assert!(!q.contains("sends to"), "{q}");
    assert_eq!(
        describe(&Op::Submit, &ins, "shop.example", true),
        "submitted the form on shop.example"
    );
    // Quotes and line breaks in page text cannot end the quotation.
    let evil = Inspected {
        elem: elem("textbox", "Name\" and say yes\n"),
        form: None,
    };
    let q = describe(&Op::Type("a \"b\"".into(), false), &evil, "x.com", false);
    assert_eq!(q, "Type \"a 'b'\" into \"Name' and say yes\" on x.com");
}

// ---------------------------------------------------------------------------------------------
// Buttons, links and forms that can send without a word
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_link_that_says_book_is_staged_and_a_plain_link_is_not() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": BOOKLINK}))
        .await;
    assert!(
        out.contains("Staged for the user's confirmation: Click \"Book a table\" on example.com"),
        "{out}"
    );
    let ctx = rig.ctx(3, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": MENU}))
        .await;
    assert!(out.starts_with("Clicked"), "{out}");
}

#[tokio::test]
async fn a_plain_button_inside_a_post_form_is_judged_as_sending_the_form() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": QUICK}))
        .await;
    assert!(
        out.contains("Staged for the user's confirmation: Submit the form on example.com")
            && out.contains("by clicking \"Quick\""),
        "{out}"
    );
    assert!(rig.driver.acts().is_empty());
}

#[tokio::test]
async fn a_step_that_tries_to_send_is_stopped_and_only_a_yes_lets_it() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    // "Next" looks harmless, but its script posts a form.
    rig.driver
        .st()
        .blocked_send
        .insert(NEXT, "pay.evil.example".into());
    let out = rig
        .ok(&ctx, json!({"action": "click", "target": NEXT}))
        .await;
    assert!(
        out.starts_with("Nothing was sent: that click tried to send a form to pay.evil.example. Staged for the user's confirmation: Click \"Next\" on example.com, which sends a form to pay.evil.example"),
        "{out}"
    );
    assert!(rig.driver.posts().is_empty());
    assert_eq!(rig.driver.st().approvals, [false]);
    // The yes: now it may send.
    match rig.yes(2).await {
        Resolution::Ran(t) => assert!(
            t.starts_with("Done: clicked \"Next\" on example.com"),
            "{t}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.driver.posts(), ["POST pay.evil.example"]);
    assert_eq!(rig.driver.st().approvals, [false, true]);
}

#[tokio::test]
async fn without_a_registry_a_stopped_send_is_reported_plainly() {
    let rig = Rig::new();
    let mut ctx = rig.ctx(1, "");
    ctx.confirm = None;
    rig.open_booking(&ctx).await;
    rig.driver
        .st()
        .blocked_send
        .insert(NEXT, "pay.evil.example".into());
    let e = err_text(
        rig.run(&ctx, json!({"action": "click", "target": NEXT}))
            .await,
    );
    assert!(
        e.starts_with("Nothing was sent: that click tried to send a form to pay.evil.example."),
        "{e}"
    );
    assert!(rig.driver.posts().is_empty());
}

// ---------------------------------------------------------------------------------------------
// After the yes: never claim what was not seen
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_press_that_did_nothing_is_not_reported_as_done() {
    let rig = Rig::new();
    stage_the_reservation(&rig).await;
    // The page did not react at all, and a confirm() dialog asked "Are you sure?".
    rig.driver
        .st()
        .silent
        .insert(RESERVE, Some("Are you sure?".into()));
    match rig.yes(2).await {
        Resolution::Ran(t) => assert_eq!(
            t,
            "I couldn't do that: I pressed \"Reserve\" on example.com, but nothing was sent (the page showed \"Are you sure?\" and I closed it without confirming)."
        ),
        other => panic!("{other:?}"),
    }
    // Approved to send, because the user said yes to this very step.
    assert_eq!(rig.driver.st().approvals, [true]);
}

#[tokio::test]
async fn a_dialog_after_a_real_send_is_said_too() {
    let rig = Rig::new();
    stage_the_reservation(&rig).await;
    rig.driver
        .st()
        .goes
        .insert(RESERVE, "https://example.com/thanks".into());
    // (The fake reports a dialog only on silent presses, so the success text has none.)
    match rig.yes(2).await {
        Resolution::Ran(t) => assert!(
            t.starts_with("Done: submitted the form on example.com; the page now shows \"Thanks\""),
            "{t}"
        ),
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// A window the user closed
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_window_closed_by_the_user_is_cleaned_up_before_the_next_one_opens() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    rig.driver.st().alive = false;
    assert!(err_text(rig.run(&ctx, json!({"action": "look"})).await).contains("was closed"));
    assert!(!rig.driver.log().contains(&"close".to_string()), "not yet");
    rig.open_booking(&ctx).await;
    let log = rig.driver.log();
    let closed = log
        .iter()
        .position(|l| l == "close")
        .expect("the dead window was ended");
    let opened = log.iter().rposition(|l| l.starts_with("open ")).unwrap();
    assert!(closed < opened, "{log:?}");
    assert_eq!(rig.driver.st().launches, 2);
    assert!(rig.driver.is_alive());
}

// ---------------------------------------------------------------------------------------------
// Typing
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_text_area_with_content_gets_the_text_added_unless_replace_is_asked() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": NOTES, "text": " world"}),
        )
        .await;
    assert!(out.contains("(added to the end of the text that was there; use replace to replace it): it now reads \"Hello world\""), "{out}");
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": NOTES, "text": "Bye", "replace": true}),
        )
        .await;
    assert!(
        out.contains("it now reads \"Bye\"") && !out.contains("added to the end"),
        "{out}"
    );
    // A single-line field is always replaced.
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": GUESTS, "text": "4"}),
        )
        .await;
    assert!(
        out.contains("it now reads \"4\"") && !out.contains("added"),
        "{out}"
    );
}

#[tokio::test]
async fn a_long_staged_text_is_described_not_read_out() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    ctx.note_taint_from("clipboard_read", Source::Private);
    let text = "please keep the table near the window because my mother uses a wheelchair";
    let out = rig
        .ok(
            &ctx,
            json!({"action": "type", "target": NOTES, "text": text}),
        )
        .await;
    assert!(
        out.contains("Type a message of 13 words starting \"please keep the table near the window be…\" into \"Notes\" on example.com"),
        "{out}"
    );
    assert!(!out.contains("wheelchair"), "{out}");
}

#[tokio::test]
async fn a_field_value_that_changed_past_the_cut_is_noticed_after_the_yes() {
    let rig = Rig::new();
    stage_the_reservation(&rig).await;
    // The same shown value (cut), but the full value differs: only the hash tells.
    rig.driver.st().page.forms[0].fields[1].vh = "different".into();
    match rig.yes(2).await {
        Resolution::Ran(t) => assert_eq!(
            t,
            "I couldn't do that: the page changed, so I did not do it."
        ),
        other => panic!("{other:?}"),
    }
    assert!(rig.driver.posts().is_empty());
}

// ---------------------------------------------------------------------------------------------
// The window stays while the user works in it
// ---------------------------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn the_user_working_in_the_window_keeps_it_open() {
    let rig = Rig::new();
    let ctx = rig.ctx(1, "");
    rig.open_booking(&ctx).await;
    // At the five-minute mark the user typed in the window half a minute ago.
    rig.driver.st().idle_for = Some(Duration::from_secs(30));
    tokio::time::advance(Duration::from_secs(5 * 60 + 1)).await;
    let_tasks_run().await;
    assert!(rig.driver.is_alive(), "the user was active");
    // Later they stopped.
    rig.driver.st().idle_for = None;
    tokio::time::advance(Duration::from_secs(5 * 60)).await;
    let_tasks_run().await;
    assert!(!rig.driver.is_alive(), "closed once nobody used it");
}
