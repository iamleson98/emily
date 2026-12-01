//! PDF tools: `read_pdf` (extract the text of a PDF) and `make_pdf` (render HTML to a PDF).
//!
//! Neither needs anything installed besides what the system already has:
//! - `read_pdf` uses PDFKit through `osascript` on the Mac. The path is passed as an argument of
//!   a constant script, never spliced into it. Windows has no text extraction in its built-in PDF
//!   API (`Windows.Data.Pdf` only draws pages), so there the tool says it is not available yet.
//! - `make_pdf` prints an HTML file with a headless Chromium browser (Chrome, Edge, Brave or
//!   Chromium, whichever is installed). The page runs in a sandbox of its own: no scripts, no
//!   network (a content security policy plus a host resolver that finds nothing), a private
//!   profile folder, and a private temp folder that is removed afterwards.
//!
//! Path rules are those of `read_file` / `write_file` ([`super::file_ops`]): a workspace path, or
//! with home reach a path under `~`. `make_pdf` is as sensitive as `write_file`: in the workspace
//! it writes at once, outside it the write is staged for the user's yes (or run at once in trust
//! mode), never overwrites unless asked, and keeps the undo journal and the backup folder in step.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::file_ops::{EDIT_LOCK, FileOps, Mode, change_file};
use super::files::{display_rel, resolve_existing, resolve_for_write, write_atomic};
use super::platform_paths::is_workspace_relative;
use super::undo::UndoJournal;
use super::{Tool, ToolContext, opt_str_field, str_field, summary_excerpt};
use crate::confirm::PendingAction;
use crate::error::AgentError;

/// Largest PDF `read_pdf` opens.
pub const MAX_PDF_BYTES: u64 = 20 * 1024 * 1024;
/// Largest HTML `make_pdf` accepts.
pub const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
/// Largest PDF `make_pdf` keeps.
const MAX_OUTPUT_PDF_BYTES: usize = 50 * 1024 * 1024;
/// How long the browser may take to print.
pub const RENDER_TIMEOUT: Duration = Duration::from_secs(60);
/// Characters of PDF text returned per `read_pdf` call (below the tool-result cap).
const READ_WINDOW_CHARS: usize = 7000;
/// Characters of one line `read_pdf` shows.
const READ_LINE_CHARS: usize = 500;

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
// read_pdf
// ---------------------------------------------------------------------------------------------

/// Extracts the text of a PDF in the workspace (or, with [`FileOps`], under the home folder).
pub struct ReadPdf(pub(crate) Option<FileOps>);

#[async_trait]
impl Tool for ReadPdf {
    /// Like `read_file`: a PDF from outside the workspace (a download, an attachment) may carry
    /// text that addresses the model.
    fn untrusted_for(&self, input: &Value) -> bool {
        self.0.is_some() && path_outside_workspace(input)
    }

    fn spec(&self) -> ToolSpec {
        let path_help = if self.0.is_some() {
            "Workspace-relative or ~/ path of a PDF, e.g. \"~/Downloads/cv.pdf\"."
        } else {
            "Path of a PDF relative to the workspace."
        };
        ToolSpec {
            name: "read_pdf".into(),
            description: "Read the text of a PDF file (max 20 MB): pages in order, each starting \
                          with a \"--- page N ---\" line. Only text is read, not pictures or the \
                          layout; a scanned PDF has no text. Long PDFs come in parts: the end \
                          of the answer says which `start_line` to use for the next part. You \
                          cannot edit a PDF: read it, then write the new version as HTML and \
                          render it with make_pdf."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": path_help},
                    "start_line": {"type": "integer", "minimum": 1, "description": "First line to show (default 1)."},
                    "line_count": {"type": "integer", "minimum": 1, "description": "How many lines to show at most (default: as many as fit)."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Reading the PDF.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let rel = str_field(&input, "path")?;
        let number = |key: &str| input.get(key).and_then(Value::as_u64).map(|n| n as usize);
        let (start, count) = (number("start_line"), number("line_count"));
        if !has_pdf_name(rel) {
            return Err(err("that is not a PDF: the file name must end in .pdf"));
        }
        let full = match &self.0 {
            None => resolve_existing(&ctx.workspace, rel)?,
            Some(ops) => ops.resolve(ctx, rel, Mode::Existing)?.full,
        };
        check_pdf_file(&full)?;
        let text = extract_text(&full).await?;
        Ok(line_window(&text, start.unwrap_or(1).max(1), count))
    }
}

/// The file must be a regular PDF of a sane size.
fn check_pdf_file(full: &Path) -> Result<(), AgentError> {
    let meta = std::fs::metadata(full)?;
    if meta.is_dir() {
        return Err(err("that is a folder; use list_files"));
    }
    if !meta.is_file() {
        return Err(err("that is not a regular file"));
    }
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
async fn extract_text(full: &Path) -> Result<String, AgentError> {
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

/// Windows has `Windows.Data.Pdf`, but it only draws pages; it cannot give the text. Saying so
/// is better than a fake.
#[cfg(not(target_os = "macos"))]
async fn extract_text(_full: &Path) -> Result<String, AgentError> {
    Err(err(
        "reading PDFs is not available on this system yet (it needs macOS). Tell the user so; \
         do not try another way.",
    ))
}

/// Tidy extracted text: no NULs or other control characters (but tabs and newlines), no trailing
/// spaces.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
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

/// `text` from line `start` (1-based), at most `count` lines and about [`READ_WINDOW_CHARS`]
/// characters. The last line says how many lines there are and where to continue.
fn line_window(text: &str, start: usize, count: Option<usize>) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines
        .iter()
        .all(|l| l.trim().is_empty() || l.starts_with("--- page "))
    {
        return "(no text found in this PDF; it may be a scan made of pictures)".into();
    }
    let total = lines.len();
    if start > total {
        return format!("(start_line {start} is past the end; the PDF text has {total} lines)");
    }
    let mut out = String::new();
    let mut chars = 0;
    let mut shown = 0;
    for line in lines
        .iter()
        .skip(start - 1)
        .take(count.unwrap_or(usize::MAX))
    {
        let line = if line.chars().count() > READ_LINE_CHARS {
            let head: String = line.chars().take(READ_LINE_CHARS).collect();
            format!("{head} …[line cut after {READ_LINE_CHARS} characters]")
        } else {
            (*line).to_owned()
        };
        let row_chars = line.chars().count() + 1;
        if shown > 0 && chars + row_chars > READ_WINDOW_CHARS {
            break;
        }
        out.push_str(&line);
        out.push('\n');
        chars += row_chars;
        shown += 1;
    }
    let end = start - 1 + shown;
    out.push_str(&format!("[lines {start}-{end} of {total}"));
    if end < total {
        out.push_str(&format!(
            "; call read_pdf again with start_line={} for the next part",
            end + 1
        ));
    }
    out.push(']');
    out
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

const NO_BROWSER: &str = "I cannot make PDFs here: no Chromium browser was found (Google Chrome, \
Microsoft Edge, Chromium or Brave). Tell the user to install Google Chrome, then try again.";

fn find_browser() -> Result<PathBuf, AgentError> {
    let home = super::platform_paths::home_dir();
    let candidates = browser_candidates(Os::current(), home.as_deref(), &|k| std::env::var(k).ok());
    pick_browser(&candidates, Path::is_file).ok_or_else(|| err(NO_BROWSER))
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

/// `html` with [`CSP_META`] as the first thing in its head (added when there is no head).
pub(crate) fn with_csp(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let after_tag = |name: &str| -> Option<usize> {
        let at = lower.find(name)?;
        // The tag name must end there (`<head>` yes, `<header>` no).
        let next = lower.as_bytes().get(at + name.len()).copied()?;
        if !matches!(next, b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/') {
            return None;
        }
        Some(at + lower[at..].find('>')? + 1)
    };
    if let Some(i) = after_tag("<head") {
        return format!("{}{CSP_META}{}", &html[..i], &html[i..]);
    }
    if let Some(i) = after_tag("<html") {
        return format!("{}<head>{CSP_META}</head>{}", &html[..i], &html[i..]);
    }
    format!("<!doctype html><html><head>{CSP_META}</head><body>{html}</body></html>")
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
        // No page may reach the network, whatever it asks for.
        "--host-resolver-rules=MAP * ~NOTFOUND".into(),
        format!("--user-data-dir={}", profile.display()),
        format!("--print-to-pdf={}", pdf.display()),
        file_url(page),
    ]
}

/// Print `html` to PDF bytes with the browser at `browser`.
async fn render_pdf(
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
    cmd.creation_flags(0x0800_0000); // no console window
    let mut child = cmd
        .spawn()
        .map_err(|e| err(format!("could not start the browser: {e}")))?;
    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            return Err(AgentError::Cancelled);
        }
        r = tokio::time::timeout(RENDER_TIMEOUT, child.wait()) => match r {
            Ok(r) => r.map_err(|e| err(format!("the browser failed: {e}")))?,
            Err(_) => {
                let _ = child.kill().await;
                return Err(err(format!(
                    "making the PDF took longer than {} seconds and was stopped",
                    RENDER_TIMEOUT.as_secs()
                )));
            }
        },
    };
    let bytes = std::fs::read(&pdf).unwrap_or_default();
    if bytes.is_empty() || !bytes.starts_with(b"%PDF") {
        let tail = std::fs::read_to_string(&log).unwrap_or_default();
        let tail: Vec<&str> = tail.lines().rev().take(3).collect();
        return Err(err(format!(
            "the browser did not produce a PDF (exit status {status}){}",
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

/// Put `bytes` at `target`. Outside the workspace (`backup_env`) an existing file is first copied
/// to the backup folder. The journal learns about it so `undo_change` can take it back, unless
/// the file it replaces is too big to keep a copy of.
fn install(
    target: &Path,
    bytes: &[u8],
    label: &str,
    journal: Option<&UndoJournal>,
    backup_env: Option<&super::file_ops::FileEnv>,
) -> Result<bool, AgentError> {
    let existed = target.symlink_metadata().is_ok();
    let before = if existed {
        UndoJournal::read_current(target)
    } else {
        None
    };
    // An existing file that cannot be copied for the journal (too big) must not be recorded as
    // "new": undo would delete it.
    let journal = journal.filter(|_| !existed || before.is_some());
    let prior = journal.map(|j| j.save_before(before.as_deref()));
    match backup_env {
        Some(env) => {
            change_file(env, target, bytes)?;
        }
        None => write_atomic(target, bytes)?,
    }
    let journaled = if let (Some(j), Some(prior)) = (journal, prior) {
        j.record_content(prior, target, label, "write", bytes);
        true
    } else {
        false
    };
    Ok(journaled)
}

fn size_text(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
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
                "Make a PDF file from HTML. Write the complete document yourself: one HTML page \
                 with all CSS inline in a <style> tag (no scripts, no web fonts, no images from \
                 the internet: the page is printed offline; pictures only as data: URLs). Put \
                 `@page {{ size: A4; margin: 14mm }}` in the CSS for the paper size and margins. \
                 Short document: pass it inline as `html`. Long document: a long call is cut \
                 off, so write the HTML to a file first in pieces (write_file, then \
                 append_file) and pass its path as `html_path` instead (exactly one of the \
                 two). It never replaces an existing file unless `overwrite` is true; to \
                 \"edit\" a PDF, read it with read_pdf and save the new version under a new \
                 name.{where_}"
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": path_help},
                    "html": {"type": "string", "description": "The complete HTML document with inline CSS (short documents). Not together with html_path."},
                    "html_path": {"type": "string", "description": "Path of an .html file (workspace-relative or under ~) holding the complete document, for long documents. Not together with html."},
                    "overwrite": {"type": "boolean", "description": "Replace the file if it exists (default false). The old file is kept so undo_change can bring it back."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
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
        let (target, direct) = match &self.0 {
            None => (resolve_for_write(&ctx.workspace, rel)?, true),
            Some(ops) => {
                let r = ops.resolve(ctx, rel, Mode::Write)?;
                let direct = r.in_workspace && is_workspace_relative(rel);
                (r.full, direct)
            }
        };
        let existed = match target.symlink_metadata() {
            Ok(m) if !m.is_file() => return Err(err("that path is not a regular file")),
            Ok(_) => true,
            Err(_) => false,
        };
        if existed && !overwrite {
            return Err(err(
                "a file with that name already exists; choose another name (for example add \
                 \"(updated)\"), or pass overwrite true only if the user wants it replaced",
            ));
        }
        // Fail before anybody is asked when nothing can render it.
        let browser = find_browser()?;
        let shown = match &self.0 {
            Some(ops) => ops.show(ctx, &target),
            None => display_rel(&ctx.workspace, &target),
        };
        if direct {
            let journal = self.0.as_ref().map(|ops| Arc::clone(ops.journal()));
            return make_now(&browser, &html, &target, &shown, journal, None, &ctx.cancel).await;
        }
        // Only a tool with home reach can resolve to a path outside the workspace.
        let Some(ops) = self.0.as_ref() else {
            return Err(err("that path leaves the workspace"));
        };
        let description = if existed {
            format!(
                "Replace {shown} with a new PDF; a backup of the original is kept ({} of HTML)",
                size_text(html.len())
            )
        } else {
            format!("Create the PDF {shown}")
        };
        let env = Arc::clone(ops.env());
        let journal = Arc::clone(ops.journal());
        let workspace = ctx.workspace.clone();
        let action = PendingAction::new("make_pdf", description, move |cancel| async move {
            // Re-check the target under the same rules (a link may have appeared since).
            let again = super::file_ops::resolve_user_path(
                &target.to_string_lossy(),
                &workspace,
                &env,
                Mode::Write,
            )?;
            if again.full != target {
                return Err(err("the file's location changed since I asked"));
            }
            let _guard = EDIT_LOCK.lock().await;
            make_now(
                &browser,
                &html,
                &target,
                &shown,
                Some(journal),
                Some(env),
                &cancel,
            )
            .await
        });
        ctx.stage_or_run(action).await
    }
}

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

/// Render and install; the text for the model (or the user) afterwards.
async fn make_now(
    browser: &Path,
    html: &str,
    target: &Path,
    shown: &str,
    journal: Option<Arc<UndoJournal>>,
    backup_env: Option<Arc<super::file_ops::FileEnv>>,
    cancel: &CancellationToken,
) -> Result<String, AgentError> {
    let bytes = render_pdf(browser, html, cancel).await?;
    let target = target.to_path_buf();
    let shown = shown.to_owned();
    let len = bytes.len();
    tokio::task::spawn_blocking(move || {
        let existed = target.symlink_metadata().is_ok();
        let journaled = install(
            &target,
            &bytes,
            &shown,
            journal.as_deref(),
            backup_env.as_deref(),
        )?;
        Ok::<_, AgentError>(format!(
            "{} {shown} ({}){}",
            if existed { "Replaced" } else { "Made" },
            size_text(len),
            if existed && journaled {
                "; undo_change can put the old file back"
            } else {
                ""
            }
        ))
    })
    .await
    .map_err(|e| err(format!("write failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};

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
    fn csp_goes_first_in_the_head() {
        let a = with_csp("<!doctype html><html><head><title>t</title></head><body>x</body></html>");
        assert!(a.starts_with(
            "<!doctype html><html><head><meta http-equiv=\"Content-Security-Policy\""
        ));
        assert_eq!(a.matches("Content-Security-Policy").count(), 1);
        let b = with_csp("<HTML lang=en><BODY>x</BODY></HTML>");
        assert!(b.starts_with("<HTML lang=en><head><meta"), "{b}");
        let c = with_csp("<header>x</header>");
        assert!(c.starts_with("<!doctype html>") && c.contains("<body><header>x</header></body>"));
        // `<header>` is not `<head>`.
        let d = with_csp("<html><header>h</header></html>");
        assert!(d.starts_with("<html><head><meta"), "{d}");
        assert!(a.contains("default-src 'none'"));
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
    }

    #[test]
    fn long_pdf_text_comes_in_parts() {
        let text: String = (1..=400)
            .map(|i| format!("line number {i} with some words in it\n"))
            .collect();
        let first = line_window(&text, 1, None);
        assert!(first.chars().count() < READ_WINDOW_CHARS + 200);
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
        let next = line_window(&text, n + 1, Some(2));
        assert!(next.starts_with(&format!("line number {} ", n + 1)));
        assert!(next.ends_with(&format!(
            "[lines {}-{} of 400; call read_pdf again with start_line={} for the next part]",
            n + 1,
            n + 2,
            n + 3
        )));
        assert!(line_window(&text, 999, None).contains("past the end"));
        assert!(line_window("--- page 1 ---\n\n", 1, None).contains("no text found"));
    }

    #[test]
    fn extracted_text_is_tidied() {
        assert_eq!(clean_text("a \r\nb\u{0}c\t\nd"), "a\nb c\nd");
    }

    #[tokio::test]
    async fn read_pdf_checks_the_file_before_anything_else() {
        let tmp = TempDir::new("readpdf");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("notes.txt"), "hi").unwrap();
        std::fs::write(ws.join("fake.pdf"), "not really").unwrap();
        std::fs::write(ws.join("big.pdf"), b"%PDF-1.4").unwrap();
        std::fs::create_dir(ws.join("dir.pdf")).unwrap();
        let ctx = test_ctx(&ws);
        let tool = ReadPdf(None);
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
        assert!(tool.spoken_hint(&json!({})).unwrap().contains("PDF"));
        // Only a file from outside the workspace is untrusted, and only with home reach.
        assert!(!tool.untrusted_for(&json!({"path": "~/Downloads/a.pdf"})));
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
        assert!(spec.description.contains("read_pdf") && spec.description.contains("@page"));
    }

    /// Needs Google Chrome (or Edge, Brave, Chromium) and macOS; opens no window. Run with
    /// `cargo test -p emily-agent pdf_round_trip -- --ignored`.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "needs an installed Chromium browser"]
    async fn pdf_round_trip_through_chrome_and_pdfkit() {
        let tmp = TempDir::new("pdfround");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ctx = test_ctx(&ws);
        let html = "<!doctype html><html><head><meta charset=utf-8><style>@page { size: A4; margin: 14mm } \
                    body { font-family: sans-serif }</style></head><body><h1>Jane Example</h1>\
                    <p>Rust engineer. Café résumé.</p><div style=\"page-break-before: always\">\
                    <p>Second page: skills</p></div><script>document.body.innerHTML='SCRIPT RAN'</script>\
                    <img src=\"http://example.invalid/x.png\"></body></html>";
        let out = MakePdf(None)
            .call(json!({"path": "out/cv.pdf", "html": html}), &ctx)
            .await
            .unwrap();
        assert!(out.starts_with("Made out/cv.pdf"), "{out}");
        let bytes = std::fs::read(ws.join("out/cv.pdf")).unwrap();
        assert!(bytes.starts_with(b"%PDF"));
        let text = ReadPdf(None)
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
        let text = ReadPdf(None)
            .call(json!({"path": "out/cv.pdf"}), &ctx)
            .await
            .unwrap();
        assert!(text.contains("New") && !text.contains("Jane"), "{text}");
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
}
