//! PDF tools: the text extraction behind `read_doc` (see [`super::office::read`]) and `make_pdf`
//! (render HTML to a PDF).
//!
//! Neither needs anything installed besides what the system already has:
//! - the extraction uses PDFKit through `osascript` on the Mac. The path is passed as an argument of
//!   a constant script, never spliced into it. Windows has no text extraction in its built-in PDF
//!   API (`Windows.Data.Pdf` only draws pages), so there (and on Linux) the pure-Rust
//!   `pdf-extract` crate reads the text, page by page, on a blocking thread; a page it cannot
//!   read (or panics on) is named as unreadable instead of failing the whole file.
//! - `make_pdf` on the Mac prints with the WebKit that ships with macOS, through a small helper
//!   program next to Emily (`emily-pdf-helper`, see `crates/emily-pdf-helper`): no browser needs
//!   to be installed. The page runs in a sandbox of its own: a content security policy first in
//!   the document, no scripts, nothing loaded from anywhere (a block-all content rule list and a
//!   navigation policy that allows only the first load, in the helper), a non-persistent data
//!   store, and a private temp folder that is removed afterwards. Elsewhere it prints with a
//!   headless Chromium browser (Chrome, Edge, Brave or Chromium, whichever is installed), with
//!   scripting switched off and a host resolver that finds nothing. On the Mac Chromium is used
//!   only with `EMILY_PDF_ENGINE=chromium` (to compare the two).
//!
//! Path rules are those of `read_file` / `write_file` ([`super::file_ops`]): a workspace path, or
//! with home reach a path under `~`. `make_pdf` adds a built-in print stylesheet for its `style`
//! ([`super::office::theme`]) and is as sensitive as `write_file`: in the workspace
//! it writes at once, outside it the write is staged for the user's yes (or run at once in trust
//! mode), never overwrites unless asked, and keeps the undo journal and the backup folder in step.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::file_ops::{FileOps, Mode};
use super::file_write::{self, Replace};
use super::files::{
    LineView, display_rel, line_window, regular_file_meta, resolve_existing, size_text,
};
use super::office::theme::{Margins, PT_PER_MM, PageGeometry, PdfStyle, with_theme};
use super::platform_paths::is_workspace_relative;
use super::{Tool, ToolContext, opt_str_field, str_field, summary_excerpt};
use crate::confirm::PendingAction;
use crate::error::AgentError;

/// Largest PDF `read_doc` opens.
pub const MAX_PDF_BYTES: u64 = 20 * 1024 * 1024;
/// Largest HTML `make_pdf` accepts.
pub const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
/// Largest PDF `make_pdf` keeps.
const MAX_OUTPUT_PDF_BYTES: usize = 50 * 1024 * 1024;
/// How long the PDF engine (the helper or the browser) may take to print.
pub const RENDER_TIMEOUT: Duration = Duration::from_secs(60);
/// How `read_doc` shows the extracted text of a PDF in parts.
const PDF_VIEW: LineView = LineView {
    tool: "read_doc",
    what: "PDF text",
    numbers: false,
};

fn err(msg: impl Into<String>) -> AgentError {
    AgentError::tool(msg.into())
}

/// Whether `input["path"]` names something outside the workspace (see `read_file`).
fn path_outside_workspace(input: &Value) -> bool {
    input
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|p| !is_workspace_relative(p))
}

/// A `.pdf` file name (any letter case), with something before the dot.
fn has_pdf_name(path: &str) -> bool {
    let name = path.trim().rsplit(['/', '\\']).next().unwrap_or("");
    name.len() > 4 && name.to_ascii_lowercase().ends_with(".pdf")
}

// ---------------------------------------------------------------------------------------------
// Reading (the tool is `read_doc`)
// ---------------------------------------------------------------------------------------------

/// The file must be a regular PDF of a sane size.
pub(crate) fn check_pdf_file(full: &Path) -> Result<(), AgentError> {
    let meta = regular_file_meta(full)?;
    if meta.len() > MAX_PDF_BYTES {
        return Err(err(format!(
            "the PDF is too large to read ({} bytes, limit {MAX_PDF_BYTES})",
            meta.len()
        )));
    }
    let mut head = [0u8; 5];
    let n = {
        use std::io::Read;
        std::fs::File::open(full)?.read(&mut head)?
    };
    if &head[..n] != b"%PDF-" {
        return Err(err("that file is not a PDF (it does not start with %PDF-)"));
    }
    Ok(())
}

/// Constant JXA script: argv[0] is the absolute path of the PDF. Answers with the text of every
/// page, each after a `--- page N ---` line.
#[cfg(target_os = "macos")]
pub(crate) const EXTRACT_SCRIPT: &str = r#"function run(argv) {
  ObjC.import('PDFKit');
  var url = $.NSURL.fileURLWithPath(argv[0]);
  var doc = $.PDFDocument.alloc.initWithURL(url);
  if (doc.isNil()) { throw new Error('PDFKit could not open this file as a PDF'); }
  if (doc.isLocked) { throw new Error('the PDF is password protected'); }
  var n = doc.pageCount;
  var out = [];
  for (var i = 0; i < n; i++) {
    var page = doc.pageAtIndex(i);
    var s = page.string;
    out.push('--- page ' + (i + 1) + ' ---\n' + (s.isNil() ? '' : ObjC.unwrap(s)));
  }
  return out.join('\n');
}"#;

#[cfg(target_os = "macos")]
pub(crate) async fn extract_text(full: &Path) -> Result<String, AgentError> {
    use super::mac::osa;
    let arg = full.to_string_lossy();
    let text = osa::run(
        osa::Lang::JavaScript,
        EXTRACT_SCRIPT,
        &[&arg],
        Duration::from_secs(25),
    )
    .await
    .map_err(|e| err(format!("could not read the PDF: {e}")))?;
    Ok(clean_text(&text))
}

/// How long the text extraction may take where it runs in Emily's own process.
#[cfg(not(target_os = "macos"))]
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(60);

/// Windows and Linux: `Windows.Data.Pdf` only draws pages and cannot give the text, so the
/// pure-Rust `pdf-extract` reads it. Same output as on the Mac: each page after a
/// `--- page N ---` line. A scan (pages of pictures) gives pages without text, which
/// [`pdf_text_window`] reports as such.
#[cfg(not(target_os = "macos"))]
pub(crate) async fn extract_text(full: &Path) -> Result<String, AgentError> {
    let bytes = tokio::fs::read(full)
        .await
        .map_err(|e| err(format!("could not read the PDF: {e}")))?;
    // A reader thread cannot be stopped from outside: after the time limit it is left to
    // finish on its own (its answer is dropped). At most two run at once, so reads of a PDF
    // that hangs the reader cannot pile up threads; each holds a slot until it really ends.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let slot = tokio::time::timeout(EXTRACT_TIMEOUT, SLOTS.acquire())
        .await
        .map_err(|_| err("another PDF is still being read; try again in a minute"))?
        .map_err(|e| err(format!("could not read the PDF: {e}")))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    // A big stack: the PDF parser recurses into nested objects, and a stack overflow cannot be
    // caught (it would end Emily), so it gets far more room than a normal thread.
    std::thread::Builder::new()
        .name("emily-pdf-text".into())
        .stack_size(PDF_THREAD_STACK)
        .spawn(move || {
            let _slot = slot;
            let _ = tx.send(pages_text(&bytes));
        })
        .map_err(|e| err(format!("could not read the PDF: {e}")))?;
    let text = tokio::time::timeout(EXTRACT_TIMEOUT, rx)
        .await
        .map_err(|_| err("reading the PDF took too long and was stopped"))?
        .map_err(|_| err("could not read the PDF: the reader stopped unexpectedly"))?
        .map_err(|e| err(format!("could not read the PDF: {e}")))?;
    Ok(clean_text(&text))
}

/// The stack of the PDF reader's thread.
#[cfg(not(target_os = "macos"))]
const PDF_THREAD_STACK: usize = 64 * 1024 * 1024;

/// The text of every page of the PDF in `bytes`, each after a `--- page N ---` line. A page the
/// reader fails on (or panics on: `pdf-extract` asserts on some odd files) gets a line saying
/// so, never made-up text.
#[cfg(not(target_os = "macos"))]
pub(crate) fn pages_text(bytes: &[u8]) -> Result<String, String> {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let loaded = catch_unwind(AssertUnwindSafe(|| pdf_extract::Document::load_mem(bytes)))
        .map_err(|_| "the PDF reader could not open this file (it may be damaged)".to_owned())?;
    let mut doc = loaded.map_err(|e| {
        if bytes.windows(8).any(|w| w == b"/Encrypt") {
            "the PDF is password protected".to_owned()
        } else {
            format!("this file could not be opened as a PDF ({e})")
        }
    })?;
    if doc.is_encrypted() && doc.decrypt("").is_err() {
        return Err("the PDF is password protected".into());
    }
    let numbers: Vec<u32> = doc.get_pages().keys().copied().collect();
    if numbers.is_empty() {
        return Err("the PDF has no pages".into());
    }
    let mut out = Vec::with_capacity(numbers.len());
    for (i, n) in numbers.into_iter().enumerate() {
        let mut text = String::new();
        let done = catch_unwind(AssertUnwindSafe(|| {
            let mut dev = pdf_extract::PlainTextOutput::new(&mut text);
            pdf_extract::output_doc_page(&doc, &mut dev, n).map_err(|e| e.to_string())
        }));
        let body = match done {
            Ok(Ok(())) => text.trim().to_owned(),
            Ok(Err(e)) => format!("(this page could not be read: {e})"),
            Err(_) => "(this page could not be read)".to_owned(),
        };
        out.push(format!("--- page {} ---\n{body}", i + 1));
    }
    Ok(out.join("\n"))
}

/// Tidy extracted text: no NULs or other control characters (but tabs and newlines), no trailing
/// spaces.
fn clean_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The extracted text from line `start` (1-based), in parts like `read_file`.
pub(crate) fn pdf_text_window(text: &str, start: usize, count: Option<usize>) -> String {
    if text
        .lines()
        .all(|l| l.trim().is_empty() || l.starts_with("--- page "))
    {
        return "(no text found in this PDF; it may be a scan made of pictures)".into();
    }
    line_window(text, start, count, &PDF_VIEW)
}

// ---------------------------------------------------------------------------------------------
// Finding a browser
// ---------------------------------------------------------------------------------------------

/// Operating system families the browser search knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Os {
    Mac,
    Windows,
    Other,
}

impl Os {
    fn current() -> Self {
        if cfg!(target_os = "macos") {
            Os::Mac
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Other
        }
    }
}

/// Where a Chromium browser usually is, best choice first. `env` looks up an environment
/// variable (Windows install folders); `home` is the user's home folder (per-user installs).
pub(crate) fn browser_candidates(
    os: Os,
    home: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    match os {
        Os::Mac => {
            let apps = [
                ("Google Chrome.app", "Google Chrome"),
                ("Microsoft Edge.app", "Microsoft Edge"),
                ("Chromium.app", "Chromium"),
                ("Brave Browser.app", "Brave Browser"),
            ];
            let mut roots = vec![PathBuf::from("/Applications")];
            if let Some(h) = home {
                roots.push(h.join("Applications"));
            }
            for (app, exe) in apps {
                for root in &roots {
                    out.push(root.join(app).join("Contents/MacOS").join(exe));
                }
            }
        }
        Os::Windows => {
            let dirs: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
                .iter()
                .filter_map(|k| env(k))
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .collect();
            // Edge ships with Windows, so it comes first.
            let apps = [
                ("Microsoft/Edge/Application", "msedge.exe"),
                ("Google/Chrome/Application", "chrome.exe"),
                ("BraveSoftware/Brave-Browser/Application", "brave.exe"),
                ("Chromium/Application", "chrome.exe"),
            ];
            for (folder, exe) in apps {
                for d in &dirs {
                    out.push(d.join(folder).join(exe));
                }
            }
        }
        Os::Other => {
            for p in [
                "/usr/bin/google-chrome",
                "/usr/bin/google-chrome-stable",
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
                "/usr/bin/microsoft-edge",
                "/usr/bin/brave-browser",
            ] {
                out.push(PathBuf::from(p));
            }
        }
    }
    out
}

/// The first of `candidates` for which `is_file` holds.
pub(crate) fn pick_browser(
    candidates: &[PathBuf],
    is_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    candidates.iter().find(|p| is_file(p)).cloned()
}

/// Said when a Chromium browser is the engine (everywhere but the Mac, and on the Mac with
/// `EMILY_PDF_ENGINE=chromium`) and none is installed.
const NO_BROWSER: &str = "I cannot make PDFs here: no Chromium browser was found (Google Chrome, \
Microsoft Edge, Chromium or Brave). Tell the user to install Google Chrome, then try again.";

/// Said on the Mac when Emily's own PDF program is missing from her install.
#[cfg(target_os = "macos")]
const NO_HELPER: &str = "I cannot make PDFs right now: Emily's PDF program (emily-pdf-helper) is \
missing from her install. Tell the user to reinstall Emily, then try again.";

fn find_browser() -> Result<PathBuf, AgentError> {
    let home = super::platform_paths::home_dir();
    let candidates = browser_candidates(Os::current(), home.as_deref(), &|k| std::env::var(k).ok());
    pick_browser(&candidates, Path::is_file).ok_or_else(|| err(NO_BROWSER))
}

/// What prints the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Engine {
    /// Emily's helper program, which prints with the WebKit of macOS.
    #[cfg(target_os = "macos")]
    WebKit(PathBuf),
    /// A headless Chromium-based browser.
    Chromium(PathBuf),
}

/// The file name of the helper program.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const HELPER_NAME: &str = "emily-pdf-helper";

/// Whether `EMILY_PDF_ENGINE` (its value, when set) asks for the Chromium engine.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn wants_chromium(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("chromium"))
}

/// Where the helper program may be, best first: the file `EMILY_PDF_HELPER` names, then the one
/// next to the running program (inside `Emily.app`, and in a cargo `target/<profile>` folder,
/// both next to `emily`), then, when the running program is a cargo test (it lives somewhere
/// below `target/debug` or `target/release`, deeper with cargo's newer build layout), the one in
/// that profile folder.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn helper_candidates(env: Option<&str>, exe: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(e) = env.map(str::trim).filter(|e| !e.is_empty()) {
        out.push(PathBuf::from(e));
    }
    if let Some(dir) = exe.and_then(Path::parent) {
        out.push(dir.join(HELPER_NAME));
        // Only in development builds: an installed release app never looks outside its folder.
        #[cfg(any(test, debug_assertions))]
        for up in dir.ancestors().skip(1) {
            if up
                .file_name()
                .is_some_and(|n| n == "debug" || n == "release")
            {
                out.push(up.join(HELPER_NAME));
                break;
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn find_helper() -> Option<PathBuf> {
    let env = std::env::var("EMILY_PDF_HELPER").ok();
    // `emily` may be started through a symlink (`~/.local/bin/emily` points into the app).
    let exe = std::env::current_exe()
        .ok()
        .map(|e| e.canonicalize().unwrap_or(e));
    pick_browser(
        &helper_candidates(env.as_deref(), exe.as_deref()),
        Path::is_file,
    )
}

/// The engine to print with: on the Mac the WebKit helper (Chromium only when
/// `EMILY_PDF_ENGINE=chromium`), everywhere else a Chromium browser.
fn find_engine() -> Result<Engine, AgentError> {
    #[cfg(target_os = "macos")]
    if !wants_chromium(std::env::var("EMILY_PDF_ENGINE").ok().as_deref()) {
        return find_helper()
            .map(Engine::WebKit)
            .ok_or_else(|| err(NO_HELPER));
    }
    find_browser().map(Engine::Chromium)
}

// ---------------------------------------------------------------------------------------------
// Page geometry
// ---------------------------------------------------------------------------------------------

/// The paper and margins `html` asks for, on top of those of `style`: its `style` defaults
/// ([`PdfStyle::geometry`], which equal its stylesheet's `@page` rule), then every top-level
/// `@page` rule of the document in order, each `size` and `margin` declaration replacing what
/// came before (so the last one wins, a `size` kept when a later rule only sets margins).
///
/// The engine needs the numbers itself: WebKit takes the paper from the print job and ignores
/// `@page { size }`. Its margins it takes from the `@page` rule as well, side by side, and only
/// the sides the rule does not set come from the print job; they are not added to each other.
/// So the margins passed on are the same ones the page asks for. Values this cannot read (`em`,
/// `%`, `calc()`) or that make no sense (a paper under 1 inch, margins that leave no room) are
/// skipped, as if they were not there.
///
/// Only the WebKit helper (macOS) uses it; Chromium reads `@page` itself.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn page_geometry(html: &str, style: PdfStyle) -> PageGeometry {
    let mut g = style.geometry();
    for body in page_rule_bodies(&style_text(html)) {
        for (name, value) in declarations(&body) {
            let mut next = g;
            let ok = match name.as_str() {
                "size" => parse_size(&value, (g.width, g.height)).map(|(w, h)| {
                    next.width = w;
                    next.height = h;
                }),
                "margin" => parse_margin_shorthand(&value).map(|m| next.margins = m),
                "margin-top" => parse_length(&value).map(|v| next.margins.top = v),
                "margin-right" => parse_length(&value).map(|v| next.margins.right = v),
                "margin-bottom" => parse_length(&value).map(|v| next.margins.bottom = v),
                "margin-left" => parse_length(&value).map(|v| next.margins.left = v),
                _ => None,
            };
            if ok.is_some() && geometry_is_sane(&next) {
                g = next;
            }
        }
    }
    g
}

/// A paper of 1 to 200 inches either way, and margins that leave at least 1 inch each way.
fn geometry_is_sane(g: &PageGeometry) -> bool {
    let m = &g.margins;
    (72.0..=14400.0).contains(&g.width)
        && (72.0..=14400.0).contains(&g.height)
        && [m.top, m.right, m.bottom, m.left]
            .iter()
            .all(|v| v.is_finite() && *v >= 0.0)
        && g.width - m.left - m.right >= 72.0
        && g.height - m.top - m.bottom >= 72.0
}

/// The text of every `<style>` element of `html`, in order, without CSS comments.
fn style_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut css = String::new();
    let mut from = 0;
    while let Some(open) = lower[from..].find("<style").map(|i| i + from) {
        let after = open + "<style".len();
        // `<styled>` is not a style element.
        if !lower[after..]
            .chars()
            .next()
            .is_some_and(|c| c == '>' || c == '/' || c.is_whitespace())
        {
            from = after;
            continue;
        }
        let Some(gt) = lower[after..].find('>').map(|i| i + after + 1) else {
            break;
        };
        let end = lower[gt..].find("</style").map_or(html.len(), |i| i + gt);
        css.push_str(&html[gt..end]);
        css.push('\n');
        from = end;
    }
    strip_css_comments(&css)
}

fn strip_css_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        out.push(' ');
        rest = match rest[i + 2..].find("*/") {
            Some(j) => &rest[i + 2 + j + 2..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// The text between the braces of every top-level plain `@page` rule (not `@page :first`, not
/// one inside `@media`), in order.
fn page_rule_bodies(css: &str) -> Vec<String> {
    let chars: Vec<char> = css.chars().collect();
    let mut bodies = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        // The prelude: up to `{` (a block) or `;` (a statement such as @import), outside quotes.
        let start = i;
        let mut quote: Option<char> = None;
        while i < chars.len() {
            let c = chars[i];
            match quote {
                Some(q) => {
                    if c == '\\' {
                        i += 1;
                    } else if c == q {
                        quote = None;
                    }
                }
                None => match c {
                    '"' | '\'' => quote = Some(c),
                    '{' | ';' | '}' => break,
                    _ => {}
                },
            }
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let prelude: String = chars[start..i].iter().collect();
        if chars[i] != '{' {
            i += 1; // `;` or a stray `}`
            continue;
        }
        // The block, up to its matching `}`.
        let body_start = i + 1;
        let mut depth = 1;
        i += 1;
        let mut quote: Option<char> = None;
        while i < chars.len() && depth > 0 {
            let c = chars[i];
            match quote {
                Some(q) => {
                    if c == '\\' {
                        i += 1;
                    } else if c == q {
                        quote = None;
                    }
                }
                None => match c {
                    '"' | '\'' => quote = Some(c),
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                },
            }
            i += 1;
        }
        if depth != 0 {
            break; // an unclosed rule is not a rule
        }
        if prelude.trim().eq_ignore_ascii_case("@page") {
            bodies.push(chars[body_start..i - 1].iter().collect());
        }
    }
    bodies
}

/// `name: value` pairs (name lower case, `!important` dropped) at the top level of a rule body:
/// margin boxes (`@top-left { ... }`) inside it are left out.
fn declarations(body: &str) -> Vec<(String, String)> {
    let mut flat = String::new();
    let mut depth = 0;
    for c in body.chars() {
        match c {
            '{' => depth += 1,
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    flat.push(';'); // the margin box ends a declaration
                }
            }
            _ if depth == 0 => flat.push(c),
            _ => {}
        }
    }
    flat.split(';')
        .filter_map(|d| {
            let (name, value) = d.split_once(':')?;
            let value = value
                .trim()
                .trim_end_matches("!important")
                .trim()
                .to_ascii_lowercase();
            Some((name.trim().to_ascii_lowercase(), value))
        })
        .collect()
}

/// A CSS length (`12mm`, `0.5in`, `20pt`, `8px`, `0`) in points; `None` for anything else.
fn parse_length(token: &str) -> Option<f64> {
    let t = token.trim().to_ascii_lowercase();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: f64 = num.parse().ok()?;
    if !n.is_finite() {
        return None;
    }
    let per_unit = match unit {
        "" if n == 0.0 => 1.0,
        "pt" => 1.0,
        "px" => 0.75,
        "in" => 72.0,
        "mm" => PT_PER_MM,
        "cm" => PT_PER_MM * 10.0,
        "q" => PT_PER_MM / 4.0,
        "pc" => 12.0,
        _ => return None,
    };
    Some(n * per_unit)
}

/// The `margin` shorthand: one to four lengths, in CSS order (top, right, bottom, left).
fn parse_margin_shorthand(value: &str) -> Option<Margins> {
    let v: Vec<f64> = value
        .split_whitespace()
        .map(parse_length)
        .collect::<Option<_>>()?;
    let (top, right, bottom, left) = match v.as_slice() {
        [a] => (*a, *a, *a, *a),
        [a, b] => (*a, *b, *a, *b),
        [a, b, c] => (*a, *b, *c, *b),
        [a, b, c, d] => (*a, *b, *c, *d),
        _ => return None,
    };
    Some(Margins {
        top,
        right,
        bottom,
        left,
    })
}

/// The portrait size of a named paper, in whole points.
fn paper_size(name: &str) -> Option<(f64, f64)> {
    let mm = |w: f64, h: f64| ((w * PT_PER_MM).round(), (h * PT_PER_MM).round());
    Some(match name {
        "a5" => mm(148.0, 210.0),
        "a4" => mm(210.0, 297.0),
        "a3" => mm(297.0, 420.0),
        "b5" => mm(176.0, 250.0),
        "b4" => mm(250.0, 353.0),
        "jis-b5" => mm(182.0, 257.0),
        "jis-b4" => mm(257.0, 364.0),
        "letter" => (612.0, 792.0),
        "legal" => (612.0, 1008.0),
        _ => return None,
    })
}

/// The `size` property: `auto`, one or two lengths, a paper name and/or `portrait` /
/// `landscape`. `current` is what a lone orientation turns. `None` when it is `auto` or not
/// understood.
fn parse_size(value: &str, current: (f64, f64)) -> Option<(f64, f64)> {
    let words: Vec<&str> = value.split_whitespace().collect();
    let orient = |w: &str| matches!(w, "portrait" | "landscape");
    let oriented = |(w, h): (f64, f64), how: &str| {
        let (lo, hi) = (w.min(h), w.max(h));
        if how == "landscape" {
            (hi, lo)
        } else {
            (lo, hi)
        }
    };
    match words.as_slice() {
        [o] if orient(o) => Some(oriented(current, o)),
        [p] => paper_size(p).or_else(|| parse_length(p).map(|l| (l, l))),
        [a, b] if orient(b) => paper_size(a).map(|p| oriented(p, b)),
        [a, b] if orient(a) => paper_size(b).map(|p| oriented(p, a)),
        [a, b] => Some((parse_length(a)?, parse_length(b)?)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------

/// A private, empty temp folder (mode 0700 on Unix), removed on drop.
struct PrivateDir(PathBuf);

impl PrivateDir {
    fn new() -> std::io::Result<Self> {
        static N: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dir = std::env::temp_dir().join(format!(
            "emily-pdf-{}-{stamp}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        // `create_dir` (not `_all`) fails when the name is taken, so nobody else's folder is used.
        std::fs::create_dir(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self(dir))
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stops the page from running scripts or loading anything from a network or file: the text of a
/// PDF the model read must not leave the computer through an image address.
const CSP_META: &str = "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
style-src 'unsafe-inline'; img-src data:; font-src data:\">";

/// `html` with [`CSP_META`] at the very start (after a leading doctype, which must stay first):
/// before anything the document itself can say, so nothing in it (a comment holding `<head>`, a
/// tag that only looks like one) can move the policy out of effect. The parser puts a `<meta>`
/// that comes first into the implied head.
pub(crate) fn with_csp(html: &str) -> String {
    let at = leading_doctype_end(html).unwrap_or(0);
    format!("{}{CSP_META}{}", &html[..at], &html[at..])
}

/// Where a doctype at the start of `html` (after blanks) ends.
fn leading_doctype_end(html: &str) -> Option<usize> {
    let rest = html.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let start = html.len() - rest.len();
    let head = rest.as_bytes().get(..9)?;
    head.eq_ignore_ascii_case(b"<!doctype")
        .then(|| rest.find('>').map(|i| start + i + 1))
        .flatten()
}

/// `html` without the `<link>` tags that only tell a browser to contact a server ahead of time:
/// `preconnect`, `dns-prefetch`, `prefetch`, `preload`, `prerender`. A content security policy
/// does not cover them, and a looked-up host name (`//secret-words.example.com`) can carry text
/// out of the computer even when nothing is ever loaded. The helper blocks the loads as well;
/// these tags are removed so that no hint is acted on at all. A `rel` that uses a character
/// reference (`dns&#45;prefetch`) is removed too: a real `rel` never needs one.
pub(crate) fn strip_resource_hints(html: &str) -> String {
    static LINK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static REL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let link = LINK.get_or_init(|| {
        // A `<link ...>` tag; quoted attribute values may hold `>`.
        regex::Regex::new(r#"(?is)<link(?:[\s/](?:[^>"']|"[^"]*"|'[^']*')*)?>"#)
            .unwrap_or_else(|_| unreachable!("constant pattern"))
    });
    let rel = REL.get_or_init(|| {
        regex::Regex::new(r#"(?is)[\s/"']rel\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>"']+))"#)
            .unwrap_or_else(|_| unreachable!("constant pattern"))
    });
    link.replace_all(html, |caps: &regex::Captures| {
        let tag = &caps[0];
        let hint = rel.captures_iter(tag).any(|c| {
            let value = c
                .get(1)
                .or_else(|| c.get(2))
                .or_else(|| c.get(3))
                .map_or("", |m| m.as_str())
                .to_ascii_lowercase();
            value.contains('&')
                || value.split_ascii_whitespace().any(|t| {
                    matches!(
                        t,
                        "preconnect" | "dns-prefetch" | "prefetch" | "preload" | "prerender"
                    )
                })
        });
        if hint { String::new() } else { tag.to_owned() }
    })
    .into_owned()
}

/// `html` with a `<!doctype html>` at the start unless it has one. Without a doctype a browser
/// lays the page out in quirks mode (tables do not inherit the font size, boxes size differently),
/// and the model writes only body HTML.
pub(crate) fn with_doctype(html: &str) -> String {
    if leading_doctype_end(html).is_some() {
        html.to_owned()
    } else {
        format!("<!doctype html>{html}")
    }
}

/// A `file://` URL for a local path (spaces and other odd characters escaped).
pub(crate) fn file_url(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !s.starts_with('/') {
        out.push('/'); // C:/Users/... -> file:///C:/Users/...
    }
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The browser's command-line arguments for printing `page` to `pdf` with a profile in `profile`.
pub(crate) fn browser_args(page: &Path, pdf: &Path, profile: &Path) -> Vec<String> {
    vec![
        "--headless=new".into(),
        "--disable-gpu".into(),
        "--no-pdf-header-footer".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-extensions".into(),
        "--disable-sync".into(),
        // No page may reach the network, whatever it asks for, and none runs a script.
        "--host-resolver-rules=MAP * ~NOTFOUND".into(),
        "--blink-settings=scriptEnabled=false".into(),
        format!("--user-data-dir={}", profile.display()),
        format!("--print-to-pdf={}", pdf.display()),
        file_url(page),
    ]
}

/// Wait for `child` to end. Cancelling kills it; so does `RENDER_TIMEOUT`.
async fn wait_for_engine(
    child: &mut tokio::process::Child,
    who: &str,
    cancel: &CancellationToken,
) -> Result<std::process::ExitStatus, AgentError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            Err(AgentError::Cancelled)
        }
        r = tokio::time::timeout(RENDER_TIMEOUT, child.wait()) => match r {
            Ok(r) => r.map_err(|e| err(format!("{who} failed: {e}"))),
            Err(_) => {
                let _ = child.kill().await;
                Err(err(format!(
                    "making the PDF took longer than {} seconds and was stopped",
                    RENDER_TIMEOUT.as_secs()
                )))
            }
        },
    }
}

/// The PDF the engine wrote at `pdf`, if the engine succeeded and the file is a whole PDF (starts
/// with `%PDF`, ends with `%%EOF` in its last kilobyte) of a sane size. Otherwise the error, with
/// `why` (what the exit status says) and the last lines of the engine's own log. When the engine
/// failed, whatever file it left is removed first: a part written before a crash is never used.
fn read_pdf(
    pdf: &Path,
    log: &Path,
    who: &str,
    why: &str,
    status: std::process::ExitStatus,
) -> Result<Vec<u8>, AgentError> {
    let bytes = if status.success() {
        std::fs::read(pdf).unwrap_or_default()
    } else {
        let _ = std::fs::remove_file(pdf);
        Vec::new()
    };
    let tail_of = &bytes[bytes.len().saturating_sub(1024)..];
    let complete = tail_of.windows(5).any(|w| w == b"%%EOF");
    if bytes.is_empty() || !bytes.starts_with(b"%PDF") || !complete {
        let tail = std::fs::read_to_string(log).unwrap_or_default();
        let tail: Vec<&str> = tail.lines().rev().take(3).collect();
        return Err(err(format!(
            "{who} did not produce a PDF ({why}){}",
            if tail.is_empty() {
                String::new()
            } else {
                format!(
                    ": {}",
                    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
                )
            }
        )));
    }
    if bytes.len() > MAX_OUTPUT_PDF_BYTES {
        return Err(err("the PDF came out too large; make the document smaller"));
    }
    Ok(bytes)
}

/// Print `html` (the themed document) to PDF bytes with `engine`.
async fn render_pdf(
    engine: &Engine,
    html: &str,
    style: PdfStyle,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, AgentError> {
    match engine {
        #[cfg(target_os = "macos")]
        Engine::WebKit(helper) => render_pdf_webkit(helper, html, style, cancel).await,
        Engine::Chromium(browser) => {
            let _ = style; // Chromium takes the paper from the page's own `@page` rule
            render_pdf_chromium(browser, html, cancel).await
        }
    }
}

/// The helper's command-line arguments: the page, the PDF, the paper and the margins (points).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn helper_args(page: &Path, pdf: &Path, g: &PageGeometry) -> Vec<String> {
    let mut a = vec![page.display().to_string(), pdf.display().to_string()];
    for v in [
        g.width,
        g.height,
        g.margins.top,
        g.margins.right,
        g.margins.bottom,
        g.margins.left,
    ] {
        a.push(format!("{v:.3}"));
    }
    a
}

/// What the helper's exit status means (its own codes, see `crates/emily-pdf-helper`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn helper_exit_reason(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(0) => "it exited without writing a PDF".into(),
        Some(1) => "it could not set up the page printer".into(),
        Some(2) => "the page could not be loaded".into(),
        Some(3) => "printing failed".into(),
        Some(4) => "it took too long".into(),
        Some(n) => format!("exit status {n}"),
        None => format!("it stopped unexpectedly ({status})"),
    }
}

/// Print `html` with the WebKit helper: the page in a private folder, the paper and margins on
/// the command line, a PDF back (or an error with the helper's last words).
#[cfg(target_os = "macos")]
async fn render_pdf_webkit(
    helper: &Path,
    html: &str,
    style: PdfStyle,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, AgentError> {
    let dir = PrivateDir::new().map_err(|e| err(format!("could not make a temp folder: {e}")))?;
    let page = dir.0.join("page.html");
    let pdf = dir.0.join("out.pdf");
    let log = dir.0.join("helper.log");
    std::fs::write(&page, with_csp(html))?;
    let log_file = std::fs::File::create(&log)?;
    let mut cmd = tokio::process::Command::new(helper);
    cmd.args(helper_args(&page, &pdf, &page_geometry(html, style)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file))
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| err(format!("could not start the PDF helper: {e}")))?;
    let status = wait_for_engine(&mut child, "the PDF helper", cancel).await?;
    read_pdf(
        &pdf,
        &log,
        "the PDF helper",
        &helper_exit_reason(status),
        status,
    )
}

/// Print `html` to PDF bytes with the browser at `browser`.
async fn render_pdf_chromium(
    browser: &Path,
    html: &str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, AgentError> {
    let dir = PrivateDir::new().map_err(|e| err(format!("could not make a temp folder: {e}")))?;
    let page = dir.0.join("page.html");
    let pdf = dir.0.join("out.pdf");
    let log = dir.0.join("browser.log");
    std::fs::write(&page, with_csp(html))?;
    let log_file = std::fs::File::create(&log)?;
    let mut cmd = tokio::process::Command::new(browser);
    cmd.args(browser_args(&page, &pdf, &dir.0.join("profile")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file))
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(super::CREATE_NO_WINDOW);
    let mut child = cmd
        .spawn()
        .map_err(|e| err(format!("could not start the browser: {e}")))?;
    let status = wait_for_engine(&mut child, "the browser", cancel).await?;
    read_pdf(
        &pdf,
        &log,
        "the browser",
        &format!("exit status {status}"),
        status,
    )
}

/// Renders HTML to a PDF file in the workspace (or, with [`FileOps`], under the home folder).
pub struct MakePdf(pub(crate) Option<FileOps>);

#[async_trait]
impl Tool for MakePdf {
    fn sensitive(&self) -> bool {
        true
    }

    /// As `write_file`: with home reach a write outside the workspace is only staged, so only
    /// workspace-relative writes (done at once) are blocked after untrusted content was read.
    fn sensitive_for(&self, input: &Value) -> bool {
        self.stays_in_workspace(input)
    }

    fn stays_in_workspace(&self, input: &Value) -> bool {
        self.0.is_none() || !path_outside_workspace(input)
    }

    fn confirm_summary(&self, input: &Value) -> Option<String> {
        let path = summary_excerpt(opt_str_field(input, "path")?, 60);
        if input.get("html").and_then(Value::as_str).is_none()
            && input.get("html_path").and_then(Value::as_str).is_none()
        {
            return None;
        }
        Some(format!("make a PDF at {path}"))
    }

    fn timeout(&self) -> Duration {
        RENDER_TIMEOUT + Duration::from_secs(30)
    }

    fn spec(&self) -> ToolSpec {
        let (where_, path_help) = if self.0.is_some() {
            (
                " Under ~ (outside the workspace) it asks the user first.",
                "Where to save it: a workspace-relative or ~/ path ending in .pdf, e.g. \
                 \"~/Downloads/cv (updated).pdf\".",
            )
        } else {
            (
                "",
                "Where to save it: a path relative to the workspace, ending in .pdf.",
            )
        };
        ToolSpec {
            name: "make_pdf".into(),
            description: format!(
                "Make a PDF from HTML you write. `style` (default report; cv, letter or \
                 slides) adds the page, fonts, colours and table look, so write only body \
                 HTML: h1-h3, p, ul, table; for slides one <section> per 16:9 page. No scripts, \
                 web fonts or internet images (it is printed offline; pictures only as data: \
                 URLs); your own <style> wins over the theme. Pass the whole document as `html` \
                 in this one call; `html_path` (an .html file you wrote) only for a very long \
                 one (exactly one of the two). A bare name like cv.pdf saves in the workspace \
                 folder. The tool opens the saved PDF again and says its page count: no need \
                 to read it back. It never replaces an existing file unless `overwrite` is \
                 true. To change a PDF: read_doc it, rewrite the whole document \
                 keeping unchanged text word for word, and save it under a new name next to the \
                 original (\"<name> (updated).pdf\"); then say where it is and offer to open \
                 it (open_file).{where_}"
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": path_help},
                    "html": {"type": "string", "description": "The whole document as HTML. Not with html_path."},
                    "html_path": {"type": "string", "description": "Path of an .html file holding the HTML (only for a very long document). Not with html."},
                    "style": {"type": "string", "enum": ["report", "cv", "letter", "slides"]},
                    "overwrite": {"type": "boolean", "description": "Replace an existing file (default false); undo_change can restore it."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Making the PDF.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let rel = str_field(&input, "path")?;
        let overwrite = input
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !has_pdf_name(rel) {
            return Err(err("the file name must end in .pdf"));
        }
        let style = match opt_str_field(&input, "style") {
            None => PdfStyle::Report,
            Some(s) => PdfStyle::parse(s).ok_or_else(|| {
                err(format!(
                    "style \"{s}\" is not one of report, cv, letter, slides"
                ))
            })?,
        };
        let html = self.load_html(&input, ctx)?;
        if html.trim().is_empty() {
            return Err(err("the HTML is empty"));
        }
        if html.len() > MAX_HTML_BYTES {
            return Err(err(format!(
                "the HTML is too large ({} bytes, limit {MAX_HTML_BYTES})",
                html.len()
            )));
        }
        let file_write::WriteTarget { full, direct } =
            file_write::write_target(self.0.as_ref(), ctx, rel)?;
        let existed = match full.symlink_metadata() {
            Ok(m) if !m.is_file() => return Err(err("that path is not a regular file")),
            Ok(_) => true,
            Err(_) => false,
        };
        // Said before anybody is asked; checked again inside the write.
        if existed && !overwrite {
            return Err(err(ALREADY_EXISTS));
        }
        let html_size = size_text(html.len());
        // Before the theme goes in: only the model's own text counts.
        let expects_text = html_has_visible_text(&html);
        // The theme goes in last: it is not the model's text, so it does not count against it.
        let html = with_doctype(&strip_resource_hints(&with_theme(&html, style)));
        // Fail before anybody is asked when nothing can render it.
        let engine = find_engine()?;
        let shown = match &self.0 {
            Some(ops) => ops.show(ctx, &full),
            None => display_rel(&ctx.workspace, &full),
        };
        let description = if existed {
            format!(
                "Replace {shown} with a new PDF; a backup of the original is kept ({html_size} of HTML)"
            )
        } else {
            format!("Create the PDF {shown}")
        };
        let job = PdfJob {
            ops: self.0.clone(),
            engine,
            style,
            html,
            full,
            shown,
            replace: if overwrite {
                Replace::Allow
            } else {
                Replace::Refuse(ALREADY_EXISTS)
            },
            direct,
            expects_text,
        };
        if direct {
            return job.run(&ctx.cancel).await;
        }
        // Only a tool with home reach can resolve to a path outside the workspace.
        let Some(ops) = self.0.clone() else {
            return Err(err("that path leaves the workspace"));
        };
        let workspace = ctx.workspace.clone();
        let action = PendingAction::new("make_pdf", description, move |cancel| async move {
            file_write::recheck_target(&ops, &workspace, &job.full)?;
            job.run(&cancel).await
        });
        ctx.stage_or_run(action).await
    }
}

pub(crate) const ALREADY_EXISTS: &str = "a file with that name already exists; choose another name (for \
example add \"(updated)\"), or pass overwrite true only if the user wants it replaced";

impl MakePdf {
    /// The document: the inline `html`, or the content of the file `html_path` (exactly one).
    /// The file is read here, once, so what is staged for the user's yes is what gets printed.
    fn load_html(&self, input: &Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let inline = input.get("html").and_then(Value::as_str);
        let from_file = input.get("html_path").and_then(Value::as_str);
        match (inline, from_file) {
            (Some(_), Some(_)) => Err(err("give either `html` or `html_path`, not both")),
            (None, None) => Err(err(
                "missing the document: pass `html` (short) or `html_path` (an .html file you wrote)",
            )),
            (Some(html), None) => Ok(html.to_owned()),
            (None, Some(rel)) => {
                let name = rel.trim().to_ascii_lowercase();
                if !(name.ends_with(".html") || name.ends_with(".htm")) {
                    return Err(err("`html_path` must name an .html file"));
                }
                let full = match &self.0 {
                    None => resolve_existing(&ctx.workspace, rel)?,
                    Some(ops) => ops.resolve(ctx, rel, Mode::Existing)?.full,
                };
                let meta = std::fs::metadata(&full)?;
                if !meta.is_file() {
                    return Err(err("`html_path` is not a regular file"));
                }
                if meta.len() > MAX_HTML_BYTES as u64 {
                    return Err(err(format!(
                        "the HTML file is too large ({} bytes, limit {MAX_HTML_BYTES})",
                        meta.len()
                    )));
                }
                let bytes = std::fs::read(&full)?;
                String::from_utf8(bytes).map_err(|_| err("the HTML file is not valid UTF-8"))
            }
        }
    }
}

/// One PDF to make: render the page, then put the bytes at `full`.
struct PdfJob {
    ops: Option<FileOps>,
    engine: Engine,
    style: PdfStyle,
    html: String,
    full: PathBuf,
    shown: String,
    replace: Replace,
    direct: bool,
    /// The document had visible text (so a PDF without any is blank by mistake).
    expects_text: bool,
}

impl PdfJob {
    /// Render and write; the text for the model (or the user) afterwards.
    async fn run(self, cancel: &CancellationToken) -> Result<String, AgentError> {
        let bytes = render_pdf(&self.engine, &self.html, self.style, cancel).await?;
        let len = bytes.len();
        let shown = &self.shown;
        let written = file_write::write_bytes(
            self.ops.as_ref(),
            &self.full,
            bytes,
            shown,
            self.replace,
            self.direct,
        )
        .await?;
        let check = check_saved(&self.full, self.expects_text).await;
        Ok(format!(
            "{} {shown} ({}){}\n{}",
            if written.existed { "Replaced" } else { "Made" },
            size_text(len),
            if written.existed && written.journaled {
                "; undo_change can put the old file back"
            } else {
                ""
            },
            super::office::check_line(&check)
        ))
    }
}

/// Constant JXA script: argv[0] is the absolute path of the PDF. Answers `<pages> <words>`: the
/// page count PDFKit reports and the words in the text of all pages.
#[cfg(target_os = "macos")]
const COUNT_SCRIPT: &str = r#"function run(argv) {
  ObjC.import('PDFKit');
  var doc = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(argv[0]));
  if (doc.isNil()) { throw new Error('PDFKit could not open this file as a PDF'); }
  if (doc.isLocked) { throw new Error('the PDF is password protected'); }
  var n = doc.pageCount, words = 0;
  for (var i = 0; i < n; i++) {
    var s = doc.pageAtIndex(i).string;
    if (!s.isNil()) {
      var t = ObjC.unwrap(s).trim();
      if (t.length > 0) { words += t.split(/\s+/).length; }
    }
  }
  return n + ' ' + words;
}"#;

/// Whether the HTML shows any text: something with a letter or digit outside tags, `<style>`
/// and `<script>`. A rough reading, only used to tell a blank PDF from a PDF of a blank page.
fn html_has_visible_text(html: &str) -> bool {
    let mut text = String::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        text.push_str(&rest[..open]);
        let tail = &rest[open..];
        let lower: String = tail
            .chars()
            .take(8)
            .collect::<String>()
            .to_ascii_lowercase();
        let skip_to = ["style", "script", "head"]
            .iter()
            .find(|t| lower.starts_with(&format!("<{t}")))
            .map(|t| format!("</{t}"));
        rest = match skip_to {
            Some(close) => {
                let low = tail.to_ascii_lowercase();
                match low
                    .find(&close)
                    .and_then(|c| low[c..].find('>').map(|g| c + g + 1))
                {
                    Some(end) => &tail[end..],
                    None => "",
                }
            }
            None => match tail.find('>') {
                Some(end) => &tail[end + 1..],
                None => "",
            },
        };
    }
    text.push_str(rest);
    text.chars().any(char::is_alphanumeric)
}

/// Open the PDF that was saved at `full` again: a whole PDF (starts with `%PDF-`, `%%EOF` in its
/// last kilobyte) that the system's PDF reader opens, with the page count it reports and, when
/// the document had text (`expects_text`), some text in it. When the reader does not answer the
/// result is "could not check", which says nothing against the file. Without a PDF reader (not
/// the Mac) only the first two are checked.
async fn check_saved(full: &Path, expects_text: bool) -> super::office::Check {
    let bytes = tokio::fs::read(full)
        .await
        .map_err(|e| format!("it cannot be read back: {e}"))?;
    let tail = &bytes[bytes.len().saturating_sub(1024)..];
    if !bytes.starts_with(b"%PDF-") || !tail.windows(5).any(|w| w == b"%%EOF") {
        return Err("it is not a whole PDF (no %PDF- start or %%EOF end)".into());
    }
    #[cfg(target_os = "macos")]
    {
        use super::mac::osa;
        let unchecked = |e: &dyn std::fmt::Display| format!("{}{e}", super::office::UNCHECKED);
        let arg = full.to_string_lossy();
        let answer = osa::run(
            osa::Lang::JavaScript,
            COUNT_SCRIPT,
            &[&arg],
            Duration::from_secs(25),
        )
        .await
        .map_err(|e| match e {
            // The reader answered: it does not take the file.
            AgentError::Tool(m) if m.contains("PDFKit could not open") => {
                format!("it does not open: {m}")
            }
            other => unchecked(&other),
        })?;
        let mut numbers = answer.split_whitespace().map(|n| n.parse::<usize>().ok());
        let (Some(Some(pages)), Some(Some(words))) = (numbers.next(), numbers.next()) else {
            return Err(unchecked(&format!("the PDF reader said \"{answer}\"")));
        };
        if pages == 0 {
            return Err("it opens but has no pages".into());
        }
        if expects_text && words == 0 {
            return Err(format!(
                "it opens with {pages} page{} but they hold no text, though the document had some",
                if pages == 1 { "" } else { "s" }
            ));
        }
        Ok(format!(
            "opens, {pages} page{}",
            if pages == 1 { "" } else { "s" }
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = expects_text;
        Ok("complete PDF".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};
    use crate::tools::office::read::ReadDoc;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn pdf_names() {
        for ok in [
            "a.pdf",
            "My CV (updated).PDF",
            "dir/sub/x.Pdf",
            "C:\\x\\y.pdf",
        ] {
            assert!(has_pdf_name(ok), "{ok}");
        }
        for bad in ["a.txt", ".pdf", "pdf", "a.pdf.exe", "folder.pdf/", ""] {
            assert!(!has_pdf_name(bad), "{bad}");
        }
    }

    #[test]
    fn mac_browsers_come_in_a_sensible_order() {
        let home = PathBuf::from("/Users/u");
        let c = browser_candidates(Os::Mac, Some(&home), &|_| None);
        assert_eq!(
            c[0],
            Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
        );
        assert!(c.iter().any(|p| p.ends_with("Microsoft Edge")));
        assert!(c.iter().any(|p| p.starts_with("/Users/u/Applications")));
        // The first one that exists wins.
        let edge = c
            .iter()
            .find(|p| p.ends_with("Microsoft Edge"))
            .unwrap()
            .clone();
        assert_eq!(pick_browser(&c, |p| p == edge), Some(edge));
        assert_eq!(pick_browser(&c, |_| false), None);
    }

    #[test]
    fn windows_browsers_start_with_edge_and_use_the_environment() {
        let env = env_of(&[
            ("ProgramFiles", "C:\\Program Files"),
            ("ProgramFiles(x86)", "C:\\Program Files (x86)"),
            ("LOCALAPPDATA", "C:\\Users\\u\\AppData\\Local"),
        ]);
        let c = browser_candidates(Os::Windows, None, &env);
        assert!(c[0].ends_with("msedge.exe"), "{:?}", c[0]);
        assert!(c[0].starts_with("C:\\Program Files"));
        assert!(c.iter().any(|p| p.ends_with("chrome.exe")));
        assert!(c.iter().any(|p| p.ends_with("brave.exe")));
        assert!(
            c.iter()
                .any(|p| p.starts_with("C:\\Users\\u\\AppData\\Local") && p.ends_with("chrome.exe"))
        );
        // No environment, no candidates (and no panic).
        assert!(browser_candidates(Os::Windows, None, &|_| None).is_empty());
    }

    #[test]
    fn csp_is_the_first_thing_after_a_leading_doctype() {
        let a = with_csp("<!doctype html><html><head><title>t</title></head><body>x</body></html>");
        assert!(a.starts_with("<!doctype html><meta http-equiv=\"Content-Security-Policy\""));
        assert_eq!(a.matches("Content-Security-Policy").count(), 1);
        assert!(a.contains("default-src 'none'"));
        // Without a doctype it is at byte 0, whatever the document looks like.
        for html in [
            "<HTML lang=en><BODY>x</BODY></HTML>",
            "<header>x</header>",
            "plain text",
        ] {
            assert!(with_csp(html).starts_with("<meta http-equiv=\"Content-Security-Policy\""));
        }
        // A `<head>` that sits inside a comment (or any other text) cannot take it.
        let c = with_csp("<!-- <head> --><html><head></head><body>x</body></html>");
        assert!(c.starts_with("<meta http-equiv"), "{c}");
        let d = with_csp("  \n<!DOCTYPE HTML><!-- <head> --><p>x</p>");
        assert!(d.starts_with("  \n<!DOCTYPE HTML><meta http-equiv"), "{d}");
        assert!(d.ends_with("<!-- <head> --><p>x</p>"), "{d}");
    }

    #[test]
    fn a_document_without_a_doctype_gets_one_and_the_policy_still_comes_first_after_it() {
        assert_eq!(with_doctype("<p>x</p>"), "<!doctype html><p>x</p>");
        for has in [
            "<!doctype html><p>x</p>",
            "  <!DOCTYPE HTML PUBLIC \"x\"><p>x</p>",
        ] {
            assert_eq!(with_doctype(has), has);
        }
        let page = with_csp(&with_doctype(&with_theme("<p>x</p>", PdfStyle::Cv)));
        assert!(
            page.starts_with("<!doctype html><meta http-equiv=\"Content-Security-Policy\""),
            "{page}"
        );
    }

    #[test]
    fn connection_hints_are_removed_and_other_links_stay() {
        let hints = [
            "<link rel=preconnect href=//a.example>",
            "<LINK REL=\"DNS-Prefetch\" href='//a.example'>",
            "<link href=\"//a.example\" rel='prefetch'>",
            "<link rel = \"stylesheet preload\" href=x>",
            "<link/rel=prerender href=//a.example>",
            "<link rel=preload as=image href=\"http://a.example/x?a>b\">",
            "<link rel=\"dns&#45;prefetch\" href=//a.example>",
            "<link\nrel=dns-prefetch\nhref=//a.example\n>",
            "<link href=x data-x='rel=y' rel=preconnect>",
        ];
        for h in hints {
            let out = strip_resource_hints(&format!("<p>a</p>{h}<p>b</p>"));
            assert_eq!(out, "<p>a</p><p>b</p>", "{h}");
        }
        for keep in [
            "<link rel=stylesheet href=x.css>",
            "<link rel=icon href=x>",
            "<link href=x>",
            "<a href=#preload>rel=preload</a>",
            "<p>link rel=preconnect</p>",
            "<linked rel=preconnect>",
        ] {
            assert_eq!(strip_resource_hints(keep), keep);
        }
        // Several tags in one document: only the hints go.
        assert_eq!(
            strip_resource_hints(
                "<head><link rel=icon href=i><link rel=preconnect href=//a><link rel=stylesheet href=s></head>"
            ),
            "<head><link rel=icon href=i><link rel=stylesheet href=s></head>"
        );
    }

    #[test]
    fn file_urls_are_escaped() {
        assert_eq!(
            file_url(Path::new("/tmp/a b/page.html")),
            "file:///tmp/a%20b/page.html"
        );
        assert_eq!(
            file_url(Path::new("C:\\Users\\An Na\\x.html")),
            "file:///C:/Users/An%20Na/x.html"
        );
        assert_eq!(
            file_url(Path::new("/t/é#.html")),
            "file:///t/%C3%A9%23.html"
        );
    }

    #[test]
    fn browser_arguments_are_the_documented_ones() {
        let a = browser_args(
            Path::new("/t/page.html"),
            Path::new("/t/out.pdf"),
            Path::new("/t/profile"),
        );
        for want in [
            "--headless=new",
            "--disable-gpu",
            "--no-pdf-header-footer",
            "--print-to-pdf=/t/out.pdf",
            "--user-data-dir=/t/profile",
            "file:///t/page.html",
        ] {
            assert!(a.iter().any(|x| x == want), "{want}");
        }
        assert!(a.iter().any(|x| x.starts_with("--host-resolver-rules=")));
        assert!(
            a.iter()
                .any(|x| x == "--blink-settings=scriptEnabled=false")
        );
    }

    #[test]
    fn long_pdf_text_comes_in_parts() {
        let text: String = (1..=400)
            .map(|i| format!("line number {i} with some words in it\n"))
            .collect();
        let first = pdf_text_window(&text, 1, None);
        assert!(first.chars().count() < 7000 + 200);
        assert!(first.contains("line number 1 "));
        let n: usize = first
            .rsplit("[lines 1-")
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(first.contains(&format!("start_line={}", n + 1)), "{first}");
        let next = pdf_text_window(&text, n + 1, Some(2));
        assert!(next.starts_with(&format!("line number {} ", n + 1)));
        assert!(next.ends_with(&format!(
            "[lines {}-{} of 400; call read_doc again with start_line={} for the next part]",
            n + 1,
            n + 2,
            n + 3
        )));
        assert!(pdf_text_window(&text, 999, None).contains("past the end"));
        assert!(pdf_text_window("--- page 1 ---\n\n", 1, None).contains("no text found"));
    }

    #[test]
    fn extracted_text_is_tidied() {
        assert_eq!(clean_text("a \r\nb\u{0}c\t\nd"), "a\nb c\nd");
    }

    #[tokio::test]
    async fn read_doc_checks_a_pdf_before_anything_else() {
        let tmp = TempDir::new("readpdf");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("notes.txt"), "hi").unwrap();
        std::fs::write(ws.join("fake.pdf"), "not really").unwrap();
        std::fs::write(ws.join("big.pdf"), b"%PDF-1.4").unwrap();
        std::fs::create_dir(ws.join("dir.pdf")).unwrap();
        let ctx = test_ctx(&ws);
        let tool = ReadDoc(None);
        let call = |p: &str| tool.call(json!({"path": p}), &ctx);
        let e = call("notes.txt").await.unwrap_err().to_string();
        assert!(e.contains(".pdf"), "{e}");
        let e = call("fake.pdf").await.unwrap_err().to_string();
        assert!(e.contains("not a PDF"), "{e}");
        let e = call("missing.pdf").await.unwrap_err().to_string();
        assert!(e.contains("no such file"), "{e}");
        let e = call("../x.pdf").await.unwrap_err().to_string();
        assert!(e.contains(".."), "{e}");
        let e = call("/etc/x.pdf").await.unwrap_err().to_string();
        assert!(e.contains("absolute"), "{e}");
        let e = call("dir.pdf").await.unwrap_err().to_string();
        assert!(e.contains("folder"), "{e}");
        assert!(check_pdf_file(&ws.join("big.pdf")).is_ok());
        assert!(tool.spoken_hint(&json!({})).unwrap().contains("document"));
        // Only a file from outside the workspace is untrusted, and only with home reach.
        assert!(!tool.untrusted_for(&json!({"path": "~/Downloads/a.pdf"})));
    }

    #[tokio::test]
    async fn the_saved_pdf_is_checked_for_a_start_an_end_and_pages() {
        let tmp = TempDir::new("pdfcheck");
        let at = |name: &str, bytes: &[u8]| {
            let p = tmp.path().join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        };
        let e = check_saved(&at("none.pdf", b""), true).await.unwrap_err();
        assert!(e.contains("not a whole PDF"), "{e}");
        let e = check_saved(&at("html.pdf", b"<html>"), true)
            .await
            .unwrap_err();
        assert!(e.contains("not a whole PDF"), "{e}");
        // Cut off: it starts like a PDF but never ends.
        let e = check_saved(&at("cut.pdf", b"%PDF-1.4\n1 0 obj\n"), true)
            .await
            .unwrap_err();
        assert!(e.contains("not a whole PDF"), "{e}");
        let e = check_saved(&tmp.path().join("missing.pdf"), true)
            .await
            .unwrap_err();
        assert!(e.contains("cannot be read back"), "{e}");
        // The ends are right but the reader cannot open it (only where there is a reader).
        #[cfg(target_os = "macos")]
        {
            let e = check_saved(&at("fake.pdf", b"%PDF-1.4\nnothing\n%%EOF\n"), true)
                .await
                .unwrap_err();
            assert!(
                e.contains("does not open")
                    || e.contains("no pages")
                    || e.starts_with(super::super::office::UNCHECKED),
                "{e}"
            );
        }
    }

    #[test]
    fn visible_text_is_told_from_markup_styles_and_scripts() {
        assert!(html_has_visible_text("<h1>Jane</h1>"));
        assert!(html_has_visible_text("plain words"));
        assert!(html_has_visible_text("<p>1</p>"));
        assert!(!html_has_visible_text(""));
        assert!(!html_has_visible_text("<div><br></div>"));
        assert!(!html_has_visible_text(
            "<head><title>t</title><style>p {color: red}</style></head><body><script>var a = 1;</script><div class=\"x\"></div></body>"
        ));
        assert!(!html_has_visible_text("<STYLE>a{}</STYLE><p> </p>"));
        assert!(html_has_visible_text("<style>a{}</style><p>Hi</p>"));
    }

    #[tokio::test]
    async fn make_pdf_validates_its_arguments() {
        let tmp = TempDir::new("makepdf");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("old.pdf"), b"%PDF-old").unwrap();
        let ctx = test_ctx(&ws);
        let tool = MakePdf(None);
        let html = "<html><body>hi</body></html>";
        let e = tool
            .call(json!({"path": "a.txt", "html": html}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(".pdf"), "{e}");
        let e = tool
            .call(json!({"path": "a.pdf", "html": "  "}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("empty"), "{e}");
        let e = tool
            .call(json!({"path": "a.pdf"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("html"), "{e}");
        // `html` and `html_path` exclude each other; the file must exist and be html.
        std::fs::write(ws.join("doc.html"), "<p>hello</p>").unwrap();
        std::fs::write(ws.join("doc.txt"), "<p>hello</p>").unwrap();
        std::fs::write(ws.join("empty.html"), " \n").unwrap();
        let e = tool
            .call(
                json!({"path": "a.pdf", "html": html, "html_path": "doc.html"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("not both"), "{e}");
        let e = tool
            .call(json!({"path": "a.pdf", "html_path": "doc.txt"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(".html"), "{e}");
        let e = tool
            .call(json!({"path": "a.pdf", "html_path": "nope.html"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("no such file"), "{e}");
        let e = tool
            .call(json!({"path": "a.pdf", "html_path": "../doc.html"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(".."), "{e}");
        let e = tool
            .call(json!({"path": "a.pdf", "html_path": "empty.html"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("empty"), "{e}");
        std::fs::write(ws.join("big.html"), "x".repeat(MAX_HTML_BYTES + 1)).unwrap();
        let e = tool
            .call(json!({"path": "a.pdf", "html_path": "big.html"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("too large"), "{e}");
        // A good file passes loading; only the missing browser or the existing target can stop it.
        assert_eq!(
            tool.load_html(&json!({"path": "a.pdf", "html_path": "doc.html"}), &ctx)
                .unwrap(),
            "<p>hello</p>"
        );
        let e = tool
            .call(json!({"path": "old.pdf", "html_path": "doc.html"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("already exists"), "{e}");
        let e = tool
            .call(json!({"path": "../a.pdf", "html": html}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(".."), "{e}");
        let big = "x".repeat(MAX_HTML_BYTES + 1);
        let e = tool
            .call(json!({"path": "a.pdf", "html": big}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("too large"), "{e}");
        // An existing file is never replaced unless asked (checked before any browser is needed).
        let e = tool
            .call(json!({"path": "old.pdf", "html": html}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("already exists"), "{e}");
        assert_eq!(std::fs::read(ws.join("old.pdf")).unwrap(), b"%PDF-old");
    }

    #[tokio::test]
    async fn make_pdf_checks_its_style() {
        let tmp = TempDir::new("pdfstyle");
        let ctx = test_ctx(tmp.path());
        let e = MakePdf(None)
            .call(
                json!({"path": "a.pdf", "html": "<p>x</p>", "style": "fancy"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("report, cv, letter, slides"), "{e}");
    }

    #[test]
    fn the_page_is_the_theme_then_the_models_own_style_under_the_policy() {
        let own = "<!doctype html><html><head><style>h1{color:red}</style></head><body><h1>x</h1></body></html>";
        let page = with_csp(&with_theme(own, PdfStyle::Cv));
        let csp = page.find("Content-Security-Policy").unwrap();
        let theme = page.find("@page { size: A4; margin: 14mm }").unwrap();
        let theirs = page.find("h1{color:red}").unwrap();
        assert!(
            csp < theme && theme < theirs,
            "policy first, theme, then theirs"
        );
        // The policy still allows the theme's inline style.
        assert!(CSP_META.contains("style-src 'unsafe-inline'"));
        // Slides: a 16:9 page per section.
        let slides = with_theme("<section>a</section><section>b</section>", PdfStyle::Slides);
        assert!(
            slides.contains("size: 960pt 540pt") && slides.contains("page-break-after: always")
        );
    }

    #[test]
    fn make_pdf_is_sensitive_like_write_file() {
        let t = MakePdf(None);
        assert!(t.sensitive());
        assert!(t.sensitive_for(&json!({"path": "a.pdf", "html": "x"})));
        assert_eq!(
            t.confirm_summary(&json!({"path": "a.pdf", "html": "x"}))
                .unwrap(),
            "make a PDF at a.pdf"
        );
        assert_eq!(
            t.confirm_summary(&json!({"path": "a.pdf", "html_path": "d.html"}))
                .unwrap(),
            "make a PDF at a.pdf"
        );
        assert!(t.confirm_summary(&json!({"path": "a.pdf"})).is_none());
        assert_eq!(t.timeout(), Duration::from_secs(90));
        assert!(t.spoken_hint(&json!({})).unwrap().contains("PDF"));
        let spec = t.spec();
        assert_eq!(spec.name, "make_pdf");
        assert!(spec.description.contains("read_doc") && spec.description.contains("slides"));
        assert!(spec.description.len() < 1400, "{}", spec.description.len());
    }

    #[test]
    fn the_content_security_policy_is_exactly_this() {
        assert_eq!(
            CSP_META,
            "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
             style-src 'unsafe-inline'; img-src data:; font-src data:\">"
        );
    }

    #[test]
    fn each_style_has_the_geometry_of_its_own_page_rule() {
        // The numbers handed to the engine must be what the stylesheet asks for: read the
        // stylesheet back with the parser, starting from a different style's defaults.
        for style in [
            PdfStyle::Report,
            PdfStyle::Cv,
            PdfStyle::Letter,
            PdfStyle::Slides,
        ] {
            let doc = format!("<style>{}</style>", style.css());
            let other = if style == PdfStyle::Slides {
                PdfStyle::Report
            } else {
                PdfStyle::Slides
            };
            let parsed = page_geometry(&doc, other);
            let want = style.geometry();
            let close = |a: f64, b: f64| (a - b).abs() < 0.01;
            assert!(
                close(parsed.width, want.width) && close(parsed.height, want.height),
                "{style:?}: {parsed:?} vs {want:?}"
            );
            let (p, w) = (parsed.margins, want.margins);
            assert!(
                close(p.top, w.top)
                    && close(p.right, w.right)
                    && close(p.bottom, w.bottom)
                    && close(p.left, w.left),
                "{style:?}: {parsed:?} vs {want:?}"
            );
        }
    }

    #[test]
    fn a_document_without_a_page_rule_gets_its_styles_geometry() {
        for style in [
            PdfStyle::Report,
            PdfStyle::Cv,
            PdfStyle::Letter,
            PdfStyle::Slides,
        ] {
            assert_eq!(page_geometry("<p>hi</p>", style), style.geometry());
        }
        let r = page_geometry("<p>hi</p>", PdfStyle::Report);
        assert_eq!((r.width, r.height), (595.0, 842.0));
        let s = page_geometry("<section>a</section>", PdfStyle::Slides);
        assert_eq!((s.width, s.height), (960.0, 540.0));
        assert_eq!(s.margins, Margins::all(0.0));
    }

    #[test]
    fn the_last_page_rule_wins_declaration_by_declaration() {
        let themed = with_theme(
            "<style>@page { margin: 10mm 5mm }</style><p>x</p>",
            PdfStyle::Report,
        );
        let g = page_geometry(&themed, PdfStyle::Report);
        // The theme says A4 and 20mm, the document's later rule only the margins.
        assert_eq!((g.width, g.height), (595.0, 842.0));
        let mm = |v: f64| v / PT_PER_MM;
        assert!((mm(g.margins.top) - 10.0).abs() < 0.01, "{g:?}");
        assert!((mm(g.margins.right) - 5.0).abs() < 0.01, "{g:?}");
        assert!((mm(g.margins.bottom) - 10.0).abs() < 0.01, "{g:?}");
        assert!((mm(g.margins.left) - 5.0).abs() < 0.01, "{g:?}");
        // Two rules in the document: the later one wins, per property.
        let g = page_geometry(
            "<style>@page { size: A5; margin-top: 1in } @page { size: letter landscape; \
             margin-left: 36pt !important }</style>",
            PdfStyle::Cv,
        );
        assert_eq!((g.width, g.height), (792.0, 612.0));
        assert_eq!(g.margins.top, 72.0);
        assert_eq!(g.margins.left, 36.0);
        assert!((g.margins.right - 14.0 * PT_PER_MM).abs() < 0.001, "{g:?}");
    }

    #[test]
    fn page_sizes_in_every_notation() {
        let size = |v: &str| {
            let g = page_geometry(
                &format!("<style>@page {{ size: {v}; margin: 0 }}</style>"),
                PdfStyle::Report,
            );
            (g.width, g.height)
        };
        assert_eq!(size("A4"), (595.0, 842.0));
        assert_eq!(size("a4 landscape"), (842.0, 595.0));
        assert_eq!(size("landscape A4"), (842.0, 595.0));
        assert_eq!(size("A5"), (420.0, 595.0));
        assert_eq!(size("letter"), (612.0, 792.0));
        assert_eq!(size("legal portrait"), (612.0, 1008.0));
        assert_eq!(size("13.333in 7.5in"), (13.333 * 72.0, 540.0));
        assert_eq!(size("960px 540px"), (720.0, 405.0));
        assert_eq!(size("200mm"), (200.0 * PT_PER_MM, 200.0 * PT_PER_MM));
        // A lone orientation turns the style's paper.
        assert_eq!(size("landscape"), (842.0, 595.0));
        assert_eq!(size("portrait"), (595.0, 842.0));
        // Not understood, or silly: the style's own paper stays.
        for odd in [
            "auto",
            "banana",
            "10em 10em",
            "50% 50%",
            "10pt 10pt",
            "1in 1000in",
        ] {
            assert_eq!(size(odd), (595.0, 842.0), "{odd}");
        }
    }

    #[test]
    fn margins_in_every_notation_and_silly_ones_are_ignored() {
        let m = |v: &str| {
            page_geometry(
                &format!("<style>@page {{ margin: {v} }}</style>"),
                PdfStyle::Slides,
            )
            .margins
        };
        assert_eq!(m("0"), Margins::all(0.0));
        assert_eq!(m("36pt"), Margins::all(36.0));
        assert_eq!(
            m("1in 2in"),
            Margins {
                top: 72.0,
                right: 144.0,
                bottom: 72.0,
                left: 144.0
            }
        );
        assert_eq!(
            m("1in 2in 3in"),
            Margins {
                top: 72.0,
                right: 144.0,
                bottom: 216.0,
                left: 144.0
            }
        );
        assert_eq!(
            m("10pt 20pt 30pt 40pt"),
            Margins {
                top: 10.0,
                right: 20.0,
                bottom: 30.0,
                left: 40.0
            }
        );
        // Units that cannot be turned into points here, negative margins, and margins that
        // leave no room are skipped: the style's margins (none, for slides) stay.
        for odd in [
            "2em",
            "5%",
            "auto",
            "-10pt",
            "calc(1in + 2pt)",
            "400pt",
            "1in 2in 3in 4in 5in",
        ] {
            assert_eq!(m(odd), Margins::all(0.0), "{odd}");
        }
    }

    #[test]
    fn page_rules_are_found_only_where_css_puts_them() {
        let size_of = |css: &str| {
            let g = page_geometry(&format!("<style>{css}</style>"), PdfStyle::Cv);
            (g.width, g.height)
        };
        // Inside @media, in a comment, a named or first-page rule, or in a string: not top level.
        assert_eq!(
            size_of("@media print { @page { size: A5 } }"),
            (595.0, 842.0)
        );
        assert_eq!(
            size_of("/* @page { size: A5 } */ p{color:red}"),
            (595.0, 842.0)
        );
        assert_eq!(size_of("@page :first { size: A5 }"), (595.0, 842.0));
        assert_eq!(size_of("@page wide { size: A5 }"), (595.0, 842.0));
        assert_eq!(
            size_of("p::after { content: \"@page { size: A5 }\" }"),
            (595.0, 842.0)
        );
        // After other rules, and with a margin box inside, it is found.
        assert_eq!(
            size_of(
                "p { color: red } @import 'x.css'; @PAGE { size: A5; @top-left { content: \"}\" } }"
            ),
            (420.0, 595.0)
        );
        // A rule that is never closed is not a rule.
        assert_eq!(size_of("@page { size: A5"), (595.0, 842.0));
        // `<styled>` is not a style element; a real one after it is read.
        let g = page_geometry(
            "<styled>@page { size: A3 }</styled><STYLE media=print>@page { size: A5 }</STYLE>",
            PdfStyle::Cv,
        );
        assert_eq!((g.width, g.height), (420.0, 595.0));
    }

    #[test]
    fn the_helper_gets_the_page_the_pdf_and_the_numbers() {
        let g = PdfStyle::Slides.geometry();
        let a = helper_args(Path::new("/t/page.html"), Path::new("/t/out.pdf"), &g);
        assert_eq!(
            a,
            [
                "/t/page.html",
                "/t/out.pdf",
                "960.000",
                "540.000",
                "0.000",
                "0.000",
                "0.000",
                "0.000"
            ]
        );
        let r = helper_args(
            Path::new("/t/p.html"),
            Path::new("/t/o.pdf"),
            &PdfStyle::Report.geometry(),
        );
        assert_eq!(&r[2..4], ["595.000", "842.000"]);
        assert_eq!(&r[4..], ["56.693", "56.693", "56.693", "56.693"]);
    }

    #[test]
    fn the_helper_is_looked_for_in_a_fixed_order() {
        let exe = Path::new("/Applications/Emily.app/Contents/MacOS/emily");
        assert_eq!(
            helper_candidates(Some("/opt/h"), Some(exe)),
            [
                PathBuf::from("/opt/h"),
                PathBuf::from("/Applications/Emily.app/Contents/MacOS/emily-pdf-helper"),
            ]
        );
        // No (or an empty) variable: just the sibling.
        for env in [None, Some(""), Some("  ")] {
            assert_eq!(
                helper_candidates(env, Some(exe)),
                [PathBuf::from(
                    "/Applications/Emily.app/Contents/MacOS/emily-pdf-helper"
                )]
            );
        }
        // A cargo test runs from below target/<profile> (deps, or build/<pkg>/<hash>/out):
        // the profile folder is searched too.
        for test_exe in [
            "/w/target/debug/deps/emily_agent-1a2b",
            "/w/target/debug/build/emily-agent/ab12/out/emily_agent-1a2b",
        ] {
            let test_exe = Path::new(test_exe);
            let c = helper_candidates(Some("/opt/h"), Some(test_exe));
            assert_eq!(c.len(), 3, "{c:?}");
            assert_eq!(c[0], Path::new("/opt/h"));
            assert_eq!(c[1], test_exe.parent().unwrap().join("emily-pdf-helper"));
            assert_eq!(c[2], Path::new("/w/target/debug/emily-pdf-helper"));
        }
        // A release app bundle does not look further up than its own folder.
        assert_eq!(helper_candidates(None, Some(exe)).len(), 1);
        assert!(helper_candidates(None, None).is_empty());
        // The first one that exists wins.
        let c = helper_candidates(
            Some("/opt/h"),
            Some(Path::new("/w/target/release/deps/emily_agent-1a2b")),
        );
        let second = c[1].clone();
        assert_eq!(pick_browser(&c, |p| p == second || p == c[2]), Some(second));
    }

    #[test]
    fn chromium_on_the_mac_only_when_asked() {
        assert!(wants_chromium(Some("chromium")));
        assert!(wants_chromium(Some(" Chromium ")));
        assert!(!wants_chromium(Some("webkit")));
        assert!(!wants_chromium(Some("")));
        assert!(!wants_chromium(None));
    }

    #[cfg(unix)]
    #[test]
    fn the_helpers_exit_codes_are_explained() {
        use std::os::unix::process::ExitStatusExt;
        let why = |code: i32| helper_exit_reason(std::process::ExitStatus::from_raw(code << 8));
        assert!(why(2).contains("loaded"));
        assert!(why(3).contains("printing"));
        assert!(why(4).contains("too long"));
        assert!(why(9).contains("exit status 9"));
        // Killed by a signal.
        assert!(helper_exit_reason(std::process::ExitStatus::from_raw(9)).contains("unexpectedly"));
    }

    #[cfg(unix)]
    #[test]
    fn a_pdf_that_is_not_one_is_reported_with_the_engines_last_words() {
        use std::os::unix::process::ExitStatusExt;
        let ok = std::process::ExitStatus::from_raw(0);
        let failed = std::process::ExitStatus::from_raw(3 << 8);
        let tmp = TempDir::new("readpdfcheck");
        let pdf = tmp.path().join("out.pdf");
        let log = tmp.path().join("log");
        std::fs::write(&log, "a\nb\nc\nd\n").unwrap();
        let e = read_pdf(&pdf, &log, "the PDF helper", "printing failed", failed)
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "the PDF helper did not produce a PDF (printing failed): b | c | d"
        );
        std::fs::write(&pdf, "<html>").unwrap();
        assert!(read_pdf(&pdf, &log, "x", "y", ok).is_err());
        // Starts like a PDF but was cut off (no %%EOF): not accepted.
        std::fs::write(&pdf, b"%PDF-1.4 ok").unwrap();
        assert!(read_pdf(&pdf, &log, "x", "y", ok).is_err());
        // %%EOF only far from the end does not count either.
        let mut far = b"%PDF-1.4\n%%EOF\n".to_vec();
        far.extend(vec![b' '; 2000]);
        std::fs::write(&pdf, &far).unwrap();
        assert!(read_pdf(&pdf, &log, "x", "y", ok).is_err());
        // A whole one is.
        std::fs::write(&pdf, b"%PDF-1.4 ok\n%%EOF\n").unwrap();
        assert_eq!(
            read_pdf(&pdf, &log, "x", "y", ok).unwrap(),
            b"%PDF-1.4 ok\n%%EOF\n"
        );
        // A whole-looking file left by an engine that then failed is removed and not used.
        let e = read_pdf(&pdf, &log, "the PDF helper", "it crashed", failed)
            .unwrap_err()
            .to_string();
        assert!(e.contains("did not produce a PDF (it crashed)"), "{e}");
        assert!(!pdf.exists());
    }

    /// Makes real PDFs with the WebKit helper (built with the workspace: `cargo test
    /// --workspace`, or `cargo build -p emily-pdf-helper` first) and reads them back with PDFKit.
    /// Opens no window.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn pdf_round_trip_through_webkit_and_pdfkit() {
        assert!(
            find_helper().is_some(),
            "the PDF helper is not built: run `cargo build -p emily-pdf-helper`"
        );
        assert!(matches!(find_engine(), Ok(Engine::WebKit(_))));
        let tmp = TempDir::new("pdfround");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ctx = test_ctx(&ws);
        let html = "<!doctype html><html><head><meta charset=utf-8><style>@page { size: A4; margin: 14mm } \
                    body { font-family: sans-serif }</style></head><body><h1>Jane Example</h1>\
                    <p>Rust engineer. Caf\u{e9} r\u{e9}sum\u{e9}.</p><div style=\"page-break-before: always\">\
                    <p>Second page: skills</p></div><script>document.body.innerHTML='SCRIPT RAN'</script>\
                    <img src=\"http://example.invalid/x.png\"></body></html>";
        let out = MakePdf(None)
            .call(json!({"path": "out/cv.pdf", "html": html}), &ctx)
            .await
            .unwrap();
        assert!(out.starts_with("Made out/cv.pdf"), "{out}");
        // The tool opened the saved file again itself and counted its pages.
        assert!(out.ends_with("\nChecked: opens, 2 pages."), "{out}");
        let bytes = std::fs::read(ws.join("out/cv.pdf")).unwrap();
        assert!(bytes.starts_with(b"%PDF"));
        let text = ReadDoc(None)
            .call(json!({"path": "out/cv.pdf"}), &ctx)
            .await
            .unwrap();
        assert!(text.contains("--- page 1 ---"), "{text}");
        assert!(text.contains("--- page 2 ---"), "{text}");
        assert!(
            text.contains("Jane Example") && text.contains("Rust engineer"),
            "{text}"
        );
        assert!(text.contains("Second page: skills"), "{text}");
        assert!(text.contains("Caf\u{e9}"), "{text}");
        // The script did not run.
        assert!(!text.contains("SCRIPT RAN"), "{text}");
        // A second make without overwrite is refused; with it the file is replaced.
        let e = MakePdf(None)
            .call(json!({"path": "out/cv.pdf", "html": html}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("already exists"), "{e}");
        let again = MakePdf(None)
            .call(
                json!({"path": "out/cv.pdf", "html": "<p>New</p>", "overwrite": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(again.starts_with("Replaced out/cv.pdf"), "{again}");
        assert!(again.ends_with("\nChecked: opens, 1 page."), "{again}");
        let text = ReadDoc(None)
            .call(json!({"path": "out/cv.pdf"}), &ctx)
            .await
            .unwrap();
        assert!(text.contains("New") && !text.contains("Jane"), "{text}");
        // Slides: three sections, three pages.
        let slides = MakePdf(None)
            .call(
                json!({"path": "s.pdf", "style": "slides",
                       "html": "<section><h1>One</h1></section><section><h1>Two</h1></section><section><h1>Three</h1></section>"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(slides.starts_with("Made s.pdf"), "{slides}");
        assert!(slides.ends_with("\nChecked: opens, 3 pages."), "{slides}");
        let text = ReadDoc(None)
            .call(json!({"path": "s.pdf"}), &ctx)
            .await
            .unwrap();
        assert!(
            text.contains("--- page 3 ---") && !text.contains("--- page 4 ---"),
            "{text}"
        );
        // A blank page is a PDF (one page, no words): fine when nothing was meant to show, and
        // a failed check when the document had text.
        MakePdf(None)
            .call(json!({"path": "blank.pdf", "html": "<div></div>"}), &ctx)
            .await
            .unwrap();
        let blank = ws.join("blank.pdf");
        assert_eq!(check_saved(&blank, false).await.unwrap(), "opens, 1 page");
        let e = check_saved(&blank, true).await.unwrap_err();
        assert!(e.contains("hold no text"), "{e}");
        // No leftovers of the private temp folder.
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
    }

    /// The Chromium engine, for the comparison (`EMILY_PDF_ENGINE=chromium`): needs Google Chrome
    /// (or Edge, Brave, Chromium). Run with `cargo test -p emily-agent chromium_round_trip --
    /// --ignored`.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "needs an installed Chromium browser"]
    async fn chromium_round_trip_prints_two_pages() {
        let browser = find_browser().unwrap();
        let html = with_theme(
            "<p>Rust engineer.</p><div style=\"page-break-before: always\"><p>Second page</p></div>",
            PdfStyle::Report,
        );
        let bytes = render_pdf(
            &Engine::Chromium(browser),
            &html,
            PdfStyle::Report,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(bytes.starts_with(b"%PDF"));
    }

    // -----------------------------------------------------------------------------------------
    // PDF fixtures, built here byte by byte (the repo has no PDF files): read by PDFKit on the
    // Mac and by `pdf-extract` elsewhere, so the same test checks both readers.
    // -----------------------------------------------------------------------------------------

    /// A PDF of `objects` (object 1 first), with a correct cross-reference table.
    fn build_pdf(objects: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend(o);
            out.extend(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for o in offsets {
            out.extend(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn pdf_stream(body: &str) -> Vec<u8> {
        format!("<< /Length {} >>\nstream\n{body}\nendstream", body.len()).into_bytes()
    }

    /// A PDF with one page per content stream in `pages`, the font resources `fonts` and the
    /// objects `extra` (numbered from 3 + 2 × pages).
    fn fixture_pdf(pages: &[&str], fonts: &str, extra: Vec<Vec<u8>>) -> Vec<u8> {
        let n = pages.len();
        let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 3 + i)).collect();
        let mut objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).into_bytes(),
        ];
        for i in 0..n {
            objects.push(
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font \
                     << {fonts} >> >> /Contents {} 0 R >>",
                    3 + n + i
                )
                .into_bytes(),
            );
        }
        objects.extend(pages.iter().map(|p| pdf_stream(p)));
        objects.extend(extra);
        build_pdf(&objects)
    }

    /// Two pages of Helvetica text with accented letters.
    fn latin_pdf() -> Vec<u8> {
        fixture_pdf(
            &[
                "BT /F1 18 Tf 72 700 Td (Hello Emily) Tj 0 -24 Td (Caf\\351 r\\351sum\\351) Tj ET",
                "BT /F1 12 Tf 72 700 Td (Second page) Tj ET",
            ],
            "/F1 7 0 R",
            vec![
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
                    .to_vec(),
            ],
        )
    }

    /// Japanese text in a CID font (Identity-H) with a ToUnicode map, as Japanese PDFs have.
    fn japanese_pdf() -> Vec<u8> {
        let chars = "日本語のテキスト";
        let (mut map, mut codes) = (String::new(), String::new());
        for (i, c) in chars.chars().enumerate() {
            map.push_str(&format!("<{:04X}> <{:04X}>\n", i + 1, c as u32));
            codes.push_str(&format!("{:04X}", i + 1));
        }
        let cmap = format!(
            "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << \
             /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName \
             /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\n\
             endcodespacerange\n{} beginbfchar\n{map}endbfchar\nendcmap\nCMapName currentdict \
             /CMap defineresource pop\nend\nend",
            chars.chars().count()
        );
        fixture_pdf(
            &[&format!("BT /F1 16 Tf 72 700 Td <{codes}> Tj ET")],
            "/F1 5 0 R",
            vec![
                b"<< /Type /Font /Subtype /Type0 /BaseFont /KozMinPr6N-Regular /Encoding \
                  /Identity-H /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>"
                    .to_vec(),
                b"<< /Type /Font /Subtype /CIDFontType0 /BaseFont /KozMinPr6N-Regular \
                  /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 6 >> \
                  /FontDescriptor 8 0 R /DW 1000 >>"
                    .to_vec(),
                pdf_stream(&cmap),
                b"<< /Type /FontDescriptor /FontName /KozMinPr6N-Regular /Flags 4 /FontBBox \
                  [0 -200 1000 900] /ItalicAngle 0 /Ascent 880 /Descent -120 /CapHeight 700 \
                  /StemV 80 >>"
                    .to_vec(),
            ],
        )
    }

    /// A page with only a drawn square, like a scan: no text at all.
    fn scan_pdf() -> Vec<u8> {
        fixture_pdf(&["0 0 1 rg 72 72 200 200 re f"], "", vec![])
    }

    #[tokio::test]
    async fn read_doc_reads_latin_and_japanese_pdfs_and_says_a_scan_has_no_text() {
        let tmp = TempDir::new("pdffixtures");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("latin.pdf"), latin_pdf()).unwrap();
        std::fs::write(ws.join("japanese.pdf"), japanese_pdf()).unwrap();
        std::fs::write(ws.join("scan.pdf"), scan_pdf()).unwrap();
        let ctx = test_ctx(&ws);
        let read = |p: &'static str| ReadDoc(None).call(json!({"path": p}), &ctx);
        let fact = |name: &str, text: &str| {
            let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let head: String = flat.chars().take(60).collect();
            crate::testutil::ci_fact(&format!("pdf fixture {name}: {head}"));
        };

        let latin = read("latin.pdf").await.unwrap();
        fact("latin.pdf", &latin);
        assert!(latin.contains("--- page 1 ---"), "{latin}");
        assert!(latin.contains("--- page 2 ---"), "{latin}");
        assert!(latin.contains("Hello Emily"), "{latin}");
        assert!(latin.contains("Caf\u{e9} r\u{e9}sum\u{e9}"), "{latin}");
        assert!(latin.contains("Second page"), "{latin}");
        let first = latin.find("Hello Emily").unwrap();
        assert!(first < latin.find("--- page 2 ---").unwrap(), "{latin}");

        let japanese = read("japanese.pdf").await.unwrap();
        fact("japanese.pdf", &japanese);
        assert!(japanese.contains("日本語のテキスト"), "{japanese}");

        let scan = read("scan.pdf").await.unwrap();
        fact("scan.pdf", &scan);
        assert!(scan.contains("no text found"), "{scan}");
        assert!(scan.contains("scan"), "{scan}");
    }

    /// `pdf-extract` panics on some odd files ("Descendant fonts required" here): that page is
    /// named as unreadable, the others are still read, and nothing is made up.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_page_the_reader_fails_on_is_named_and_the_others_are_read() {
        let broken = fixture_pdf(
            &[
                "BT /F1 16 Tf 72 700 Td <0001> Tj ET",
                "BT /F2 12 Tf 72 700 Td (Still here) Tj ET",
            ],
            "/F1 7 0 R /F2 8 0 R",
            vec![
                b"<< /Type /Font /Subtype /Type0 /BaseFont /X /Encoding /Identity-H >>".to_vec(),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
        );
        let text = pages_text(&broken).unwrap();
        let (one, two) = text.split_once("--- page 2 ---").unwrap();
        assert!(one.contains("(this page could not be read"), "{text}");
        assert!(two.contains("Still here"), "{text}");
        // Not a PDF inside: an error, not an empty text.
        let e = pages_text(b"%PDF-1.4\nrubbish\n%%EOF\n").unwrap_err();
        assert!(!e.is_empty());
    }

    /// `make_pdf` (headless Edge on Windows) then `read_doc` (`pdf-extract`). Skipped, with the
    /// reason printed, when this machine cannot make a PDF (no Chromium browser, or it does not
    /// start here).
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn make_pdf_then_read_doc_round_trip() {
        let tmp = TempDir::new("pdfroundtrip");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ctx = test_ctx(&ws);
        let html = "<!doctype html><html><head><meta charset=utf-8></head><body>\
                    <h1>Round trip</h1><p>Caf\u{e9} r\u{e9}sum\u{e9}</p><p>日本語のテキスト</p>\
                    </body></html>";
        let made = MakePdf(None)
            .call(json!({"path": "rt.pdf", "html": html}), &ctx)
            .await;
        let made = match made {
            Ok(m) => m,
            Err(e) => {
                crate::testutil::skipped(
                    "make_pdf_then_read_doc_round_trip",
                    &format!("make_pdf failed here: {e}"),
                );
                return;
            }
        };
        assert!(made.starts_with("Made rt.pdf"), "{made}");
        let text = ReadDoc(None)
            .call(json!({"path": "rt.pdf"}), &ctx)
            .await
            .unwrap();
        let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        crate::testutil::ci_fact(&format!(
            "make_pdf round trip read back: {}",
            flat.chars().take(120).collect::<String>()
        ));
        assert!(text.contains("--- page 1 ---"), "{text}");
        assert!(text.contains("Round trip"), "{text}");
        assert!(text.contains("Caf\u{e9}"), "{text}");
    }
}
