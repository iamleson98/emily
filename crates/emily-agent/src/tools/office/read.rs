//! `read_doc`: the text of a PDF, a Word file, a spreadsheet, a CSV or a PowerPoint. It replaces
//! `read_pdf`.
//!
//! - PDF: pages in order, each after a `--- page N ---` line (see [`crate::tools::pdf`]).
//! - Word (`.docx`): paragraphs, headings marked with `#`, list items with `-`, tables as
//!   tab-separated rows. Headers, footers, footnotes and text boxes are not read; a note at the
//!   end says so when the file has them.
//! - `.doc`, `.rtf`, `.odt`: on the Mac through `textutil` (no shell, with a time limit).
//!   Elsewhere `.odt` (a zip with `content.xml`) and `.rtf` ([`super::rtf`]) are read by Emily's
//!   own code; an old binary `.doc` cannot be read without Word, and the answer says to save it
//!   as `.docx`.
//! - Spreadsheets (`.xlsx`, `.xls`, `.ods`) and `.csv`: one `--- sheet Name (R rows × C cols) ---`
//!   block per sheet, rows tab-separated. A formula whose value was not stored is shown as
//!   `=FORMULA`; with `formulas: true` every formula is shown next to its value.
//! - `.pptx`: `--- slide N ---` and the text of the slide, in the order of the deck.
//!
//! Long text comes in parts like `read_file`. The path rules are those of `read_file`.

use std::io::Read;
use std::path::Path;

use async_trait::async_trait;
use calamine::{Data, Reader};
use emily_llm::ToolSpec;
use quick_xml::Reader as XmlReader;
use quick_xml::events::{BytesRef, BytesStart, Event};
use serde_json::{Value, json};

use super::{err, has_ext};
use crate::error::AgentError;
use crate::tools::file_ops::{FileOps, Mode};
use crate::tools::files::{LineView, line_window, regular_file_meta, resolve_existing};
use crate::tools::pdf;
use crate::tools::platform_paths::is_workspace_relative;
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext, str_field};

/// Largest file `read_doc` opens.
pub const MAX_DOC_BYTES: u64 = 20 * 1024 * 1024;
/// Largest `document.xml` (or slide) read out of a zip.
const MAX_XML_BYTES: u64 = 50 * 1024 * 1024;
/// A zip whose parts claim to unpack to more than this is refused (a zip bomb).
const MAX_UNPACKED_BYTES: u64 = 300 * 1024 * 1024;
/// Text produced for one file; the rest is counted, not shown.
const MAX_TEXT_BYTES: usize = 32 * 1024 * 1024;
/// Columns of one sheet that are shown; the rest is counted.
const MAX_COLS_PER_SHEET: usize = 60;
/// Sheets that are shown.
const MAX_SHEETS: usize = 40;
/// Characters of one cell that are shown.
const MAX_CELL_CHARS: usize = 300;
/// Decimals kept when a stored number is shown (hides 0.30000000000000004).
const NUMBER_DECIMALS: usize = 10;
/// Empty rows between two rows that are shown as blank lines; more are counted.
const EMPTY_ROWS_SHOWN: u32 = 20;
/// How long `textutil` may take.
#[cfg(target_os = "macos")]
const TEXTUTIL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

const DOC_VIEW: LineView = LineView {
    tool: "read_doc",
    what: "document text",
    numbers: false,
};

/// What kind of document a file name says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocKind {
    Pdf,
    Word,
    Sheet,
    Csv,
    Slides,
    Textutil,
}

fn kind_of(path: &str) -> Option<DocKind> {
    Some(if has_ext(path, &["pdf"]) {
        DocKind::Pdf
    } else if has_ext(path, &["docx"]) {
        DocKind::Word
    } else if has_ext(path, &["xlsx", "xlsm", "xls", "ods"]) {
        DocKind::Sheet
    } else if has_ext(path, &["csv", "tsv"]) {
        DocKind::Csv
    } else if has_ext(path, &["pptx"]) {
        DocKind::Slides
    } else if has_ext(path, &["doc", "rtf", "odt"]) {
        DocKind::Textutil
    } else {
        return None;
    })
}

/// Reads documents in the workspace (or, with [`FileOps`], under the home folder).
pub struct ReadDoc(pub(crate) Option<FileOps>);

#[async_trait]
impl Tool for ReadDoc {
    /// Like `read_file`: a document from outside the workspace (a download, an attachment) may
    /// carry text that addresses the model.
    fn untrusted_for(&self, input: &Value) -> bool {
        self.0.is_some()
            && input
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(|p| !is_workspace_relative(p))
    }

    /// The user's own files (read from outside the workspace).
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn spec(&self) -> ToolSpec {
        let path_help = if self.0.is_some() {
            "Workspace or ~/ path."
        } else {
            "Path relative to the workspace."
        };
        ToolSpec {
            name: "read_doc".into(),
            description: "Read a PDF, Word (.docx .doc .rtf .odt), Excel, CSV or .pptx file as \
                 text. PDF: \"--- page N ---\" lines. Sheets: tab-separated rows (=F where no \
                 value is stored; formulas:true shows all). Long files come in parts: the end \
                 names the next `start_line`. A PDF cannot be edited: see make_pdf."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": path_help},
                    "start_line": {"type": "integer", "minimum": 1, "description": "First line."},
                    "line_count": {"type": "integer", "minimum": 1, "description": "Most lines."},
                    "formulas": {"type": "boolean"}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Reading the document.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let rel = str_field(&input, "path")?;
        let number = |key: &str| input.get(key).and_then(Value::as_u64).map(|n| n as usize);
        let (start, count) = (number("start_line"), number("line_count"));
        let formulas = input
            .get("formulas")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let kind = kind_of(rel).ok_or_else(|| {
            err("that is not a document I can read: the name must end in .pdf, .docx, .doc, .rtf, .odt, .xlsx, .xls, .ods, .csv or .pptx")
        })?;
        let full = match &self.0 {
            None => resolve_existing(&ctx.workspace, rel)?,
            Some(ops) => ops.resolve(ctx, rel, Mode::Existing)?.full,
        };
        let start = start.unwrap_or(1).max(1);
        if kind == DocKind::Pdf {
            pdf::check_pdf_file(&full)?;
            let text = pdf::extract_text(&full).await?;
            return Ok(pdf::pdf_text_window(&text, start, count));
        }
        let meta = regular_file_meta(&full)?;
        if meta.len() > MAX_DOC_BYTES {
            return Err(err(format!(
                "the file is too large to read ({} bytes, limit {MAX_DOC_BYTES})",
                meta.len()
            )));
        }
        let name = full
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let text = if kind == DocKind::Textutil {
            other_text(full, &name).await?
        } else {
            tokio::task::spawn_blocking(move || match kind {
                DocKind::Word => docx_text(&full),
                DocKind::Sheet => sheets_text(&full, formulas),
                DocKind::Slides => pptx_text(&full),
                _ => csv_text(&full, &name),
            })
            .await
            .map_err(|e| err(format!("reading failed: {e}")))??
        };
        if text.trim().is_empty() {
            return Ok("(no text found in this document)".into());
        }
        Ok(line_window(&text, start, count, &DOC_VIEW))
    }
}

// ---------------------------------------------------------------------------------------------
// Zip files
// ---------------------------------------------------------------------------------------------

/// Refuse a zip whose parts claim to unpack to far more than the file's size (the declared sizes
/// are checked before anything is unpacked).
fn check_unpacked(path: &Path) -> Result<(), AgentError> {
    let file = std::fs::File::open(path)?;
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return Ok(()); // not a zip (an old .xls): the reader says what is wrong
    };
    let mut total = 0u64;
    for i in 0..zip.len() {
        if let Ok(entry) = zip.by_index_raw(i) {
            total = total.saturating_add(entry.size());
        }
    }
    if total > MAX_UNPACKED_BYTES {
        return Err(err(format!(
            "the file would unpack to {} MB, more than I will open ({} MB)",
            total / 1_000_000,
            MAX_UNPACKED_BYTES / 1_000_000
        )));
    }
    Ok(())
}

fn open_zip(path: &Path, what: &str) -> Result<zip::ZipArchive<std::fs::File>, AgentError> {
    check_unpacked(path)?;
    zip::ZipArchive::new(std::fs::File::open(path)?)
        .map_err(|_| err(format!("that file is not a {what} (it is not a zip file)")))
}

/// A part of the zip as text, at most [`MAX_XML_BYTES`].
fn zip_text(zip: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Option<String> {
    let entry = zip.by_name(name).ok()?;
    let mut text = String::new();
    entry
        .take(MAX_XML_BYTES)
        .read_to_string(&mut text)
        .ok()
        .map(|_| text)
}

/// The names in the zip.
fn zip_names(zip: &zip::ZipArchive<std::fs::File>) -> Vec<String> {
    zip.file_names().flatten().map(|n| n.into_owned()).collect()
}

// ---------------------------------------------------------------------------------------------
// XML text
// ---------------------------------------------------------------------------------------------

/// The value of attribute `val` (`w:val`) of an element.
fn val_attr(e: &BytesStart<'_>) -> Option<String> {
    attr(e, b"val")
}

/// The value of the attribute whose local name is `name`.
fn attr(e: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        (a.key.local_name().as_ref() == name)
            .then(|| String::from_utf8_lossy(&a.value).into_owned())
    })
}

/// The character a reference (`&amp;`, `&#33;`) stands for.
fn entity(r: &BytesRef<'_>) -> String {
    if let Ok(Some(c)) = r.resolve_char_ref() {
        return c.to_string();
    }
    match r.decode().as_deref() {
        Ok("amp") => "&",
        Ok("lt") => "<",
        Ok("gt") => ">",
        Ok("quot") => "\"",
        Ok("apos") => "'",
        _ => "",
    }
    .to_owned()
}

/// "Heading2" or "heading 2" as 2; the title as 1.
fn heading_level(style: &str) -> Option<usize> {
    let s = style.to_ascii_lowercase().replace(' ', "");
    if s == "title" {
        return Some(1);
    }
    s.strip_prefix("heading")?
        .parse::<usize>()
        .ok()
        .map(|n| n.clamp(1, 6))
}

// ---------------------------------------------------------------------------------------------
// Word
// ---------------------------------------------------------------------------------------------

/// The text of a `.docx`, and a note on what was not read.
fn docx_text(path: &Path) -> Result<String, AgentError> {
    let mut zip = open_zip(path, "Word document")?;
    let xml = zip_text(&mut zip, "word/document.xml")
        .ok_or_else(|| err("that file is not a Word document (no word/document.xml)"))?;
    let mut text = document_text(&xml)?;
    // Headers, footers and footnotes are separate parts: read them, labelled.
    let names = zip_names(&zip);
    for (label, prefix) in [
        ("header", "word/header"),
        ("footer", "word/footer"),
        ("footnote", "word/footnotes"),
        ("endnote", "word/endnotes"),
    ] {
        for name in names
            .iter()
            .filter(|n| n.starts_with(prefix) && n.ends_with(".xml"))
        {
            let part = zip_text(&mut zip, name).unwrap_or_default();
            // A damaged header must not hide the body: say so and go on.
            match document_text(&part) {
                Ok(t) => {
                    for line in t.lines().filter(|l| !l.trim().is_empty()) {
                        text.push_str(&format!("\n[{label}] {line}"));
                    }
                }
                Err(_) => text.push_str(&format!("\n[not read: a damaged {label} part]")),
            }
        }
    }
    if xml.contains("txbxContent") {
        text.push_str("\n[not read: text boxes]");
    }
    Ok(text)
}

/// What a Word file holds, counted from its own XML: the check `make_docx` runs on what it
/// saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DocxShape {
    /// Paragraphs with text in them (table cells included).
    pub paragraphs: usize,
    /// Paragraphs in a heading style (`Heading1` ...; the title block is not one).
    pub headings: usize,
    /// Tables (a table inside a table is part of its outer table).
    pub tables: usize,
    /// Words in all paragraphs.
    pub words: usize,
}

/// Open the `.docx` at `path` and count what is in it.
pub(crate) fn docx_shape(path: &Path) -> Result<DocxShape, AgentError> {
    let mut zip = open_zip(path, "Word document")?;
    let xml = zip_text(&mut zip, "word/document.xml")
        .ok_or_else(|| err("there is no word/document.xml in it"))?;
    shape_of_xml(&xml)
}

/// [`docx_shape`] of a `.docx` still in memory (what is about to be written).
pub(crate) fn docx_shape_of_bytes(bytes: &[u8]) -> Result<DocxShape, AgentError> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| err(format!("the document is not a zip file: {e}")))?;
    let mut xml = String::new();
    zip.by_name("word/document.xml")
        .map_err(|_| err("there is no word/document.xml in it"))?
        .take(MAX_XML_BYTES)
        .read_to_string(&mut xml)?;
    shape_of_xml(&xml)
}

fn shape_of_xml(xml: &str) -> Result<DocxShape, AgentError> {
    let mut reader = XmlReader::from_str(xml);
    let mut shape = DocxShape {
        paragraphs: 0,
        headings: 0,
        tables: 0,
        words: 0,
    };
    let (mut para, mut style, mut in_text, mut depth) =
        (String::new(), None::<String>, false, 0usize);
    loop {
        let event = reader
            .read_event()
            .map_err(|e| err(format!("the document XML is damaged: {e}")))?;
        let empty = matches!(&event, Event::Empty(_));
        match event {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                b"p" => {
                    para.clear();
                    style = None;
                }
                b"pStyle" => style = val_attr(&e),
                b"t" => in_text = !empty,
                b"tbl" => {
                    if depth == 0 {
                        shape.tables += 1;
                    }
                    depth += 1;
                }
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                b"t" => in_text = false,
                b"p" => {
                    let words = para.split_whitespace().count();
                    if words > 0 {
                        shape.paragraphs += 1;
                        shape.words += words;
                    }
                    let is_heading = style.as_deref().is_some_and(|s| {
                        heading_level(s).is_some() && !s.eq_ignore_ascii_case("title")
                    });
                    if is_heading {
                        shape.headings += 1;
                    }
                    para.clear();
                }
                b"tbl" => depth = depth.saturating_sub(1),
                _ => {}
            },
            Event::Text(t) if in_text => {
                para.push_str(&t.decode().map_err(|e| err(format!("bad text: {e}")))?);
            }
            Event::GeneralRef(r) if in_text => para.push_str(&entity(&r)),
            _ => {}
        }
    }
    Ok(shape)
}

/// The text of a WordprocessingML `document.xml`.
fn document_text(xml: &str) -> Result<String, AgentError> {
    let mut reader = XmlReader::from_str(xml);
    let (mut out, mut row, mut cell): (Vec<String>, Vec<String>, Vec<String>) =
        (Vec::new(), Vec::new(), Vec::new());
    let (mut para, mut style, mut in_text) = (String::new(), None::<String>, false);
    let (mut listed, mut depth) = (false, 0usize);
    loop {
        let event = reader
            .read_event()
            .map_err(|e| err(format!("the document is damaged: {e}")))?;
        // `<w:t/>` has no end tag to switch the text off again.
        let empty = matches!(&event, Event::Empty(_));
        match event {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                b"p" => {
                    para.clear();
                    style = None;
                    listed = false;
                }
                b"pStyle" => style = val_attr(&e),
                b"numPr" => listed = true,
                b"t" => in_text = !empty,
                b"tab" => para.push('\t'),
                b"br" | b"cr" => {
                    let page = attr(&e, b"type").is_some_and(|t| t == "page");
                    if !page {
                        para.push('\n');
                    }
                }
                b"tbl" => depth += 1,
                b"tr" if depth == 1 => row.clear(),
                b"tc" if depth == 1 => cell.clear(),
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                b"t" => in_text = false,
                b"p" => {
                    let text = para.trim().to_owned();
                    if depth > 0 {
                        if !text.is_empty() {
                            cell.push(text);
                        }
                    } else if !text.is_empty() {
                        let prefix = match style.as_deref().and_then(heading_level) {
                            Some(n) => format!("{} ", "#".repeat(n)),
                            None if listed => "- ".into(),
                            None => String::new(),
                        };
                        out.push(format!("{prefix}{text}"));
                    }
                    para.clear();
                }
                b"tc" if depth == 1 => row.push(cell.join(" ").replace('\t', " ")),
                b"tr" if depth == 1 => out.push(row.join("\t")),
                b"tbl" => depth = depth.saturating_sub(1),
                _ => {}
            },
            Event::Text(t) if in_text => {
                para.push_str(&t.decode().map_err(|e| err(format!("bad text: {e}")))?);
            }
            Event::GeneralRef(r) if in_text => para.push_str(&entity(&r)),
            _ => {}
        }
    }
    Ok(out.join("\n"))
}

// ---------------------------------------------------------------------------------------------
// PowerPoint
// ---------------------------------------------------------------------------------------------

/// The paragraphs of a slide (`a:p` made of `a:t` runs).
fn slide_paragraphs(xml: &str) -> Result<Vec<String>, AgentError> {
    let mut reader = XmlReader::from_str(xml);
    let (mut out, mut para, mut in_text) = (Vec::new(), String::new(), false);
    loop {
        let event = reader
            .read_event()
            .map_err(|e| err(format!("the slide is damaged: {e}")))?;
        let empty = matches!(&event, Event::Empty(_));
        match event {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                b"p" => para.clear(),
                b"t" => in_text = !empty,
                b"br" => para.push('\n'),
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                b"t" => in_text = false,
                b"p" => {
                    let t = para.trim();
                    if !t.is_empty() {
                        out.push(t.to_owned());
                    }
                    para.clear();
                }
                _ => {}
            },
            Event::Text(t) if in_text => {
                para.push_str(&t.decode().map_err(|e| err(format!("bad text: {e}")))?);
            }
            Event::GeneralRef(r) if in_text => para.push_str(&entity(&r)),
            _ => {}
        }
    }
    Ok(out)
}

/// The slide files in the order of the deck: `p:sldIdLst` of `presentation.xml` names them by
/// relationship, `presentation.xml.rels` says which file each one is.
fn slide_order(zip: &mut zip::ZipArchive<std::fs::File>) -> Option<Vec<String>> {
    let pres = zip_text(zip, "ppt/presentation.xml")?;
    let rels = zip_text(zip, "ppt/_rels/presentation.xml.rels")?;
    let mut ids = Vec::new();
    let mut reader = XmlReader::from_str(&pres);
    loop {
        match reader.read_event().ok()? {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == b"sldId" => {
                let rid = e
                    .attributes()
                    .flatten()
                    .find(|a| a.key.as_ref() == b"r:id")
                    .map(|a| String::from_utf8_lossy(&a.value).into_owned());
                ids.extend(rid);
            }
            _ => {}
        }
    }
    let mut targets = std::collections::HashMap::new();
    let mut reader = XmlReader::from_str(&rels);
    loop {
        match reader.read_event().ok()? {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == b"Relationship" => {
                if let (Some(id), Some(target)) = (attr(&e, b"Id"), attr(&e, b"Target")) {
                    targets.insert(id, target);
                }
            }
            _ => {}
        }
    }
    let order: Vec<String> = ids
        .iter()
        .filter_map(|id| targets.get(id))
        .map(|t| {
            format!(
                "ppt/{}",
                t.trim_start_matches("/ppt/").trim_start_matches("./")
            )
        })
        .collect();
    (!order.is_empty()).then_some(order)
}

fn pptx_text(path: &Path) -> Result<String, AgentError> {
    let mut zip = open_zip(path, "PowerPoint file")?;
    let names = zip_names(&zip);
    let mut slides = slide_order(&mut zip).unwrap_or_default();
    slides.retain(|s| names.contains(s));
    if slides.is_empty() {
        // No usable order: by file number.
        let number = |n: &str| {
            n.trim_start_matches("ppt/slides/slide")
                .trim_end_matches(".xml")
                .parse::<u32>()
                .ok()
        };
        slides = names
            .iter()
            .filter(|n| n.starts_with("ppt/slides/slide") && number(n).is_some())
            .cloned()
            .collect();
        slides.sort_by_key(|n| number(n));
    }
    if slides.is_empty() {
        return Err(err("that file is not a PowerPoint file (no slides found)"));
    }
    let mut out = String::new();
    for (i, name) in slides.iter().enumerate() {
        let xml = zip_text(&mut zip, name).unwrap_or_default();
        out.push_str(&format!("--- slide {} ---\n", i + 1));
        for p in slide_paragraphs(&xml)? {
            out.push_str(&p);
            out.push('\n');
        }
    }
    if names.iter().any(|n| n.starts_with("ppt/notesSlides/")) {
        out.push_str("[not read: speaker notes]\n");
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// textutil
// ---------------------------------------------------------------------------------------------

/// Old Word files, RTF and OpenDocument text through macOS's `textutil`. No shell: the path is
/// one argument (an absolute path, so it cannot be read as an option).
#[cfg(target_os = "macos")]
async fn textutil_text(full: &Path) -> Result<String, AgentError> {
    use std::process::Stdio;
    let mut cmd = tokio::process::Command::new("/usr/bin/textutil");
    // An .odt is a zip: refuse a bomb before textutil unpacks it.
    check_unpacked(full)?;
    cmd.args(["-convert", "txt", "-encoding", "UTF-8", "-stdout"])
        .arg(full)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(TEXTUTIL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| err("reading the file took too long and was stopped"))?
        .map_err(|e| err(format!("could not run textutil: {e}")))?;
    if !out.status.success() {
        return Err(err("could not read the file (textutil could not open it)"));
    }
    let mut bytes = out.stdout;
    bytes.truncate(MAX_TEXT_BYTES);
    Ok(String::from_utf8_lossy(&bytes).replace("\r\n", "\n"))
}

/// `.doc`, `.rtf` and `.odt` on the Mac: `textutil` reads all three.
#[cfg(target_os = "macos")]
async fn other_text(full: std::path::PathBuf, _name: &str) -> Result<String, AgentError> {
    textutil_text(&full).await
}

/// `.rtf` and `.odt` elsewhere: Emily's own readers. An old binary `.doc` needs Word; a `.doc`
/// that is really RTF or a `.docx` inside (Word saves those too) is read as what it is.
#[cfg(not(target_os = "macos"))]
async fn other_text(full: std::path::PathBuf, name: &str) -> Result<String, AgentError> {
    let (doc, odt) = (has_ext(name, &["doc"]), has_ext(name, &["odt"]));
    tokio::task::spawn_blocking(move || {
        if odt {
            return odt_text(&full);
        }
        let bytes = std::fs::read(&full)?;
        if bytes.starts_with(b"{\\rtf") {
            return Ok(super::rtf::rtf_text(&bytes));
        }
        if doc {
            return if bytes.starts_with(b"PK") {
                docx_text(&full)
            } else {
                Err(err(OLD_DOC))
            };
        }
        Err(err(
            "that file is not an RTF document (it does not start with {\\rtf)",
        ))
    })
    .await
    .map_err(|e| err(format!("reading failed: {e}")))?
}

/// What `read_doc` says about an old Word `.doc` where there is no `textutil`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
const OLD_DOC: &str = "this is an old Word file (.doc, from before 2007) and I cannot read that \
                       format on this computer. Ask the user to open it in Word (or WordPad or \
                       LibreOffice) and save it as .docx, then I can read it.";

// ---------------------------------------------------------------------------------------------
// OpenDocument text
// ---------------------------------------------------------------------------------------------

/// The text of an `.odt` (a zip with `content.xml`).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn odt_text(path: &Path) -> Result<String, AgentError> {
    let mut zip = open_zip(path, "Writer document")?;
    let xml = zip_text(&mut zip, "content.xml")
        .ok_or_else(|| err("that file is not an OpenDocument text file (no content.xml)"))?;
    odt_content_text(&xml)
}

/// The text of an OpenDocument `content.xml`: headings marked with `#`, list items with `-`,
/// tables as tab-separated rows, footnotes and comments at the end, labelled. Deleted text kept
/// for change tracking, picture titles and descriptions are not read.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn odt_content_text(xml: &str) -> Result<String, AgentError> {
    let mut reader = XmlReader::from_str(xml);
    let mut out: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    // Open paragraphs (a text box inside a paragraph has its own): text and line prefix.
    let mut paras: Vec<(String, String)> = Vec::new();
    let (mut row, mut cell): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let (mut depth, mut tables, mut lists) = (0usize, 0usize, 0usize);
    // Element depth at which a skipped part, or a note or comment, began.
    let mut skip_at: Option<usize> = None;
    let mut note_at: Option<(usize, &'static str)> = None;
    loop {
        let event = reader
            .read_event()
            .map_err(|e| err(format!("the document is damaged: {e}")))?;
        let empty = matches!(&event, Event::Empty(_));
        match event {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => {
                if !empty {
                    depth += 1;
                }
                if skip_at.is_some() {
                    continue;
                }
                let local = e.local_name();
                // Alt text (`svg:title`, `svg:desc`) and a comment's author and date
                // (`dc:creator`, `dc:date`) are left out; the fields `text:title` and
                // `text:date` are text of the document and stay.
                let skipped = matches!(
                    e.name().as_ref(),
                    b"svg:desc" | b"svg:title" | b"dc:creator" | b"dc:date"
                );
                match local.as_ref() {
                    _ if skipped => {
                        if !empty {
                            skip_at = Some(depth);
                        }
                    }
                    b"tracked-changes" | b"note-citation" => {
                        if !empty {
                            skip_at = Some(depth);
                        }
                    }
                    b"note" | b"annotation" if !empty && note_at.is_none() => {
                        let label = if local.as_ref() == b"annotation" {
                            "comment"
                        } else if attr(&e, b"note-class").is_some_and(|c| c == "endnote") {
                            "endnote"
                        } else {
                            "footnote"
                        };
                        note_at = Some((depth, label));
                    }
                    b"p" | b"h" if !empty => {
                        let prefix = if local.as_ref() == b"h" {
                            let level = attr(&e, b"outline-level")
                                .and_then(|l| l.parse::<usize>().ok())
                                .unwrap_or(1)
                                .clamp(1, 6);
                            format!("{} ", "#".repeat(level))
                        } else if lists > 0 && paras.is_empty() && note_at.is_none() {
                            "- ".to_owned()
                        } else {
                            String::new()
                        };
                        paras.push((String::new(), prefix));
                    }
                    b"s" => {
                        let n = attr(&e, b"c")
                            .and_then(|c| c.parse::<usize>().ok())
                            .unwrap_or(1)
                            .min(100);
                        if let Some((text, _)) = paras.last_mut() {
                            text.push_str(&" ".repeat(n));
                        }
                    }
                    b"tab" => {
                        if let Some((text, _)) = paras.last_mut() {
                            text.push('\t');
                        }
                    }
                    b"line-break" => {
                        if let Some((text, _)) = paras.last_mut() {
                            text.push('\n');
                        }
                    }
                    b"list" if !empty => lists += 1,
                    b"table" if !empty => tables += 1,
                    b"table-row" if tables == 1 => row.clear(),
                    // An empty cell has no end tag: it is a blank column now.
                    b"table-cell" if tables == 1 && empty => row.push(String::new()),
                    b"table-cell" if tables == 1 => cell.clear(),
                    _ => {}
                }
            }
            Event::End(e) => {
                let at = depth;
                depth = depth.saturating_sub(1);
                if let Some(start) = skip_at {
                    if at == start {
                        skip_at = None;
                    }
                    continue;
                }
                if note_at.is_some_and(|(start, _)| at == start) {
                    note_at = None;
                    continue;
                }
                match e.local_name().as_ref() {
                    b"p" | b"h" => {
                        let Some((text, prefix)) = paras.pop() else {
                            continue;
                        };
                        let text = text.trim();
                        if text.is_empty() {
                            continue;
                        }
                        if let Some((_, label)) = note_at {
                            notes.push(format!("[{label}] {text}"));
                        } else if tables > 0 {
                            cell.push(text.to_owned());
                        } else {
                            out.push(format!("{prefix}{text}"));
                        }
                    }
                    b"list" => lists = lists.saturating_sub(1),
                    b"table-cell" if tables == 1 => row.push(cell.join(" ").replace('\t', " ")),
                    b"table-row" if tables == 1 => out.push(row.join("\t")),
                    b"table" => tables = tables.saturating_sub(1),
                    _ => {}
                }
            }
            Event::Text(t) if skip_at.is_none() => {
                if let Some((text, _)) = paras.last_mut() {
                    let raw = t.decode().map_err(|e| err(format!("bad text: {e}")))?;
                    push_collapsed(text, &raw);
                }
            }
            Event::GeneralRef(r) if skip_at.is_none() => {
                if let Some((text, _)) = paras.last_mut() {
                    text.push_str(&entity(&r));
                }
            }
            _ => {}
        }
    }
    out.extend(notes);
    Ok(out.join("\n"))
}

/// Append XML text the way OpenDocument shows it: each run of spaces, tabs and line ends is one
/// space (`<text:s/>`, `<text:tab/>` and `<text:line-break/>` are the real ones).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn push_collapsed(text: &mut String, raw: &str) {
    for c in raw.chars() {
        if c.is_whitespace() {
            if !text.ends_with(' ') {
                text.push(' ');
            }
        } else {
            text.push(c);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Spreadsheets and CSV
// ---------------------------------------------------------------------------------------------

/// One cell as text.
fn cell_text(d: &Data) -> String {
    let text = match d {
        Data::Empty => String::new(),
        Data::String(s) | Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => float_text(*f),
        Data::Bool(b) => b.to_string(),
        Data::DateTime(dt) => match dt.as_datetime() {
            Some(t) if t.time() == chrono::NaiveTime::MIN => t.format("%Y-%m-%d").to_string(),
            Some(t) => t.format("%Y-%m-%d %H:%M").to_string(),
            None => float_text(dt.as_f64()),
        },
        Data::Error(e) => e.to_string(),
    };
    clean_cell(&text)
}

fn float_text(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 {
        return format!("{}", f as i64);
    }
    let text = format!("{f:.NUMBER_DECIMALS$}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// One line, no tabs, not too long.
fn clean_cell(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if flat.chars().count() > MAX_CELL_CHARS {
        let head: String = flat.chars().take(MAX_CELL_CHARS).collect();
        format!("{head}…")
    } else {
        flat
    }
}

/// Column letters of a 0-based column (0 is `A`, 26 is `AA`).
fn column_letters(mut c: u32) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (c % 26) as u8);
        if c < 26 {
            break;
        }
        c = c / 26 - 1;
    }
    out.reverse();
    String::from_utf8_lossy(&out).into_owned()
}

/// The text of a sheet's rows, tab-separated; stops (and says so) when `budget` bytes of text
/// are used up.
struct SheetText {
    out: String,
    rows_shown: usize,
}

fn sheet_header(name: &str, rows: usize, width: usize, start: Option<(u32, u32)>) -> String {
    let at = match start {
        Some((r, c)) if (r, c) != (0, 0) => {
            format!(", starting at {}{}", column_letters(c), r + 1)
        }
        _ => String::new(),
    };
    format!("--- sheet {name} ({rows} rows × {width} cols{at}) ---\n")
}

fn finish_sheet(mut text: SheetText, rows: usize, width: usize) -> String {
    if text.rows_shown < rows {
        text.out.push_str(&format!(
            "… {} more rows not shown (the sheet is too big to show whole)\n",
            rows - text.rows_shown
        ));
    }
    if width > MAX_COLS_PER_SHEET {
        text.out.push_str(&format!(
            "… {} more columns not shown\n",
            width - MAX_COLS_PER_SHEET
        ));
    }
    text.out
}

/// One cell as shown: its value, or `=FORMULA` when no value is stored, or both with
/// `formulas`.
fn cell_with_formula(value: String, formula: Option<&str>, formulas: bool) -> String {
    match formula.filter(|f| !f.is_empty()) {
        Some(f) if value.is_empty() => format!("={}", clean_cell(f)),
        Some(f) if formulas => format!("{value} [={}]", clean_cell(f)),
        _ => value,
    }
}

/// An `.xlsx` read cell by cell as it comes out of the file: a sheet with a cell at A1 and one at
/// CV1048576 must not become a table of a hundred million cells. Rows are kept only for cells
/// that exist; the gaps are counted.
fn xlsx_text(path: &Path, formulas: bool) -> Result<String, AgentError> {
    let mut book: calamine::Xlsx<_> = calamine::open_workbook(path)
        .map_err(|e| err(format!("could not open the spreadsheet: {e}")))?;
    let names = book.sheet_names();
    let mut out = String::new();
    for name in names.iter().take(MAX_SHEETS) {
        let mut reader = book
            .worksheet_cells_reader(name)
            .map_err(|e| err(format!("could not read sheet {name}: {e}")))?;
        // (row, [(column, text)]) in file order, and what was seen.
        let mut rows: Vec<(u32, Vec<(u32, String)>)> = Vec::new();
        let (mut min, mut max) = ((u32::MAX, u32::MAX), (0u32, 0u32));
        let (mut bytes, mut cut) = (0usize, false);
        while let Some(cell) = reader
            .next_cell_with_formula()
            .map_err(|e| err(format!("could not read sheet {name}: {e}")))?
        {
            let (row, col) = cell.pos;
            let value = cell_text(&Data::from(cell.value));
            let text = cell_with_formula(value, cell.formula.as_deref(), formulas);
            if text.is_empty() {
                continue;
            }
            min = (min.0.min(row), min.1.min(col));
            max = (max.0.max(row), max.1.max(col));
            if bytes > MAX_TEXT_BYTES {
                cut = true;
                break;
            }
            bytes += text.len() + 1;
            match rows.last_mut() {
                Some((r, cells)) if *r == row => cells.push((col, text)),
                _ => rows.push((row, vec![(col, text)])),
            }
        }
        if rows.is_empty() {
            out.push_str(&sheet_header(name, 0, 0, None));
            out.push_str("(empty)\n");
            continue;
        }
        let (height, width) = ((max.0 - min.0 + 1) as usize, (max.1 - min.1 + 1) as usize);
        out.push_str(&sheet_header(name, height, width, Some(min)));
        let mut last_row = min.0;
        for (i, (row, cells)) in rows.iter().enumerate() {
            let gap = if i == 0 { 0 } else { row - last_row - 1 };
            match gap {
                0 => {}
                1..=EMPTY_ROWS_SHOWN => out.push_str(&"\n".repeat(gap as usize)),
                _ => out.push_str(&format!("… {gap} empty rows\n")),
            }
            let mut line: Vec<&str> =
                vec![""; (cells.last().map_or(0, |c| c.0) - min.1 + 1) as usize];
            for (col, text) in cells {
                line[(col - min.1) as usize] = text;
            }
            line.truncate(MAX_COLS_PER_SHEET);
            out.push_str(line.join("\t").trim_end_matches('\t'));
            out.push('\n');
            last_row = *row;
        }
        if width > MAX_COLS_PER_SHEET {
            out.push_str(&format!(
                "… {} more columns not shown\n",
                width - MAX_COLS_PER_SHEET
            ));
        }
        if cut {
            out.push_str("… the rest of the sheet is not shown (it is too big to show whole)\n");
        }
    }
    if names.len() > MAX_SHEETS {
        out.push_str(&format!(
            "… {} more sheets not shown\n",
            names.len() - MAX_SHEETS
        ));
    }
    Ok(out)
}

fn sheets_text(path: &Path, formulas: bool) -> Result<String, AgentError> {
    check_unpacked(path)?;
    if has_ext(&path.to_string_lossy(), &["xlsx", "xlsm"]) {
        return xlsx_text(path, formulas);
    }
    let mut book = calamine::open_workbook_auto(path)
        .map_err(|e| err(format!("could not open the spreadsheet: {e}")))?;
    let names = book.sheet_names();
    let mut out = String::new();
    for name in names.iter().take(MAX_SHEETS) {
        let range = book
            .worksheet_range(name)
            .map_err(|e| err(format!("could not read sheet {name}: {e}")))?;
        let formula_range = book.worksheet_formula(name).ok();
        let (rows, width, start) = (range.height(), range.width(), range.start());
        out.push_str(&sheet_header(name, rows, width, start));
        if rows == 0 {
            out.push_str("(empty)\n");
            continue;
        }
        let origin = start.unwrap_or((0, 0));
        let mut text = SheetText {
            out: String::new(),
            rows_shown: 0,
        };
        for (r, row) in range.rows().enumerate() {
            if out.len() + text.out.len() > MAX_TEXT_BYTES {
                break;
            }
            let cells: Vec<String> = row
                .iter()
                .take(MAX_COLS_PER_SHEET)
                .enumerate()
                .map(|(c, d)| {
                    let value = cell_text(d);
                    let formula = formula_range
                        .as_ref()
                        .and_then(|f| f.get_value((origin.0 + r as u32, origin.1 + c as u32)))
                        .filter(|f| !f.is_empty());
                    match (formula, value.is_empty(), formulas) {
                        (Some(f), true, _) => format!("={}", clean_cell(f)),
                        (Some(f), false, true) => format!("{value} [={}]", clean_cell(f)),
                        _ => value,
                    }
                })
                .collect();
            text.out.push_str(cells.join("\t").trim_end_matches('\t'));
            text.out.push('\n');
            text.rows_shown += 1;
        }
        out.push_str(&finish_sheet(text, rows, width));
    }
    if names.len() > MAX_SHEETS {
        out.push_str(&format!(
            "… {} more sheets not shown\n",
            names.len() - MAX_SHEETS
        ));
    }
    Ok(out)
}

fn csv_text(path: &Path, name: &str) -> Result<String, AgentError> {
    let bytes = std::fs::read(path)?;
    let (text, utf8) = super::decode_text(&bytes);
    let rows: Vec<Vec<String>> = super::parse_csv_as(&text, has_ext(name, &["tsv"]))
        .into_iter()
        .map(|r| r.iter().map(|c| clean_cell(c)).collect())
        .collect();
    if rows.is_empty() {
        return Ok(String::new());
    }
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = String::new();
    if !utf8 {
        out.push_str("[note: this file is not UTF-8; read as Windows-1252]\n");
    }
    out.push_str(&sheet_header(name, rows.len(), width, None));
    let mut text = SheetText {
        out: String::new(),
        rows_shown: 0,
    };
    for row in &rows {
        if text.out.len() > MAX_TEXT_BYTES {
            break;
        }
        let shown: Vec<&str> = row
            .iter()
            .take(MAX_COLS_PER_SHEET)
            .map(String::as_str)
            .collect();
        text.out.push_str(shown.join("\t").trim_end_matches('\t'));
        text.out.push('\n');
        text.rows_shown += 1;
    }
    out.push_str(&finish_sheet(text, rows.len(), width));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn kinds_by_name() {
        assert_eq!(kind_of("a/B.PDF"), Some(DocKind::Pdf));
        assert_eq!(kind_of("x.docx"), Some(DocKind::Word));
        for n in ["x.xlsx", "x.xls", "x.ods", "x.XLSM"] {
            assert_eq!(kind_of(n), Some(DocKind::Sheet), "{n}");
        }
        assert_eq!(kind_of("x.csv"), Some(DocKind::Csv));
        assert_eq!(kind_of("x.pptx"), Some(DocKind::Slides));
        for n in ["x.doc", "x.RTF", "x.odt"] {
            assert_eq!(kind_of(n), Some(DocKind::Textutil), "{n}");
        }
        assert_eq!(kind_of("x.txt"), None);
        assert_eq!(kind_of(".pdf"), None);
    }

    #[test]
    fn word_xml_text() {
        let xml = r#"<w:document xmlns:w="w"><w:body>
            <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Big &amp; bold</w:t></w:r></w:p>
            <w:p><w:r><w:t xml:space="preserve">Hello </w:t></w:r><w:r><w:tab/><w:t>there&#33;</w:t></w:r></w:p>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/></w:numPr></w:pPr><w:r><w:t>item</w:t></w:r></w:p>
            <w:p><w:r><w:br w:type="page"/></w:r></w:p>
            <w:tbl><w:tr><w:tc><w:p><w:r><w:t>A</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>B</w:t></w:r></w:p></w:tc></w:tr>
            <w:tr><w:tc><w:p><w:r><w:t>1</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>2</w:t></w:r></w:p><w:p><w:r><w:t>x</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
            <w:p><w:r><w:t>after</w:t></w:r></w:p></w:body></w:document>"#;
        assert_eq!(
            document_text(xml).unwrap(),
            "## Big & bold\nHello \tthere!\n- item\nA\tB\n1\t2 x\nafter"
        );
        assert_eq!(heading_level("heading 3"), Some(3));
        assert_eq!(heading_level("Normal"), None);
    }

    #[test]
    fn slide_xml_text() {
        let xml = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>
            <p:sp><p:txBody><a:p><a:r><a:t>Title &amp; more</a:t></a:r></a:p>
            <a:p><a:r><a:t>one</a:t></a:r><a:br/><a:r><a:t>two</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        assert_eq!(
            slide_paragraphs(xml).unwrap(),
            vec!["Title & more", "one\ntwo"]
        );
    }

    #[test]
    fn numbers_and_columns_are_shown_cleanly() {
        assert_eq!(float_text(12400.0), "12400");
        assert_eq!(float_text(0.1 + 0.2), "0.3");
        assert_eq!(float_text(-2.5), "-2.5");
        assert_eq!(clean_cell("a\tb\nc"), "a b c");
        assert!(clean_cell(&"x".repeat(400)).ends_with('…'));
        assert_eq!(column_letters(0), "A");
        assert_eq!(column_letters(25), "Z");
        assert_eq!(column_letters(26), "AA");
        assert_eq!(column_letters(701), "ZZ");
        assert_eq!(column_letters(702), "AAA");
        assert_eq!(
            cell_text(&Data::Error(calamine::CellErrorType::Div0)),
            "#DIV/0!"
        );
        assert_eq!(
            sheet_header("S", 3, 2, Some((2, 2))),
            "--- sheet S (3 rows × 2 cols, starting at C3) ---\n"
        );
        assert_eq!(
            sheet_header("S", 3, 2, Some((0, 0))),
            "--- sheet S (3 rows × 2 cols) ---\n"
        );
    }

    fn zip_file(path: &Path, parts: &[(&str, &str)]) {
        let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, body) in parts {
            w.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();
    }

    #[tokio::test]
    async fn slides_come_in_the_order_of_the_deck() {
        let tmp = TempDir::new("readdoc-pptx");
        let slide = |t: &str| {
            format!(
                r#"<p:sld xmlns:p="p" xmlns:a="a"><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:sld>"#
            )
        };
        zip_file(
            &tmp.path().join("d.pptx"),
            &[
                (
                    "ppt/presentation.xml",
                    r#"<p:presentation xmlns:p="p" xmlns:r="r"><p:sldIdLst><p:sldId id="256" r:id="rId9"/><p:sldId id="257" r:id="rId2"/></p:sldIdLst></p:presentation>"#,
                ),
                (
                    "ppt/_rels/presentation.xml.rels",
                    r#"<Relationships><Relationship Id="rId2" Target="slides/slide1.xml"/><Relationship Id="rId9" Target="slides/slide2.xml"/></Relationships>"#,
                ),
                ("ppt/slides/slide1.xml", &slide("was first")),
                ("ppt/slides/slide2.xml", &slide("now first")),
                ("ppt/notesSlides/notesSlide1.xml", "<x/>"),
            ],
        );
        let ctx = test_ctx(tmp.path());
        let out = ReadDoc(None)
            .call(json!({"path": "d.pptx"}), &ctx)
            .await
            .unwrap();
        assert!(
            out.starts_with("--- slide 1 ---\nnow first\n--- slide 2 ---\nwas first\n"),
            "{out}"
        );
        assert!(out.contains("[not read: speaker notes]"), "{out}");
    }

    #[tokio::test]
    async fn word_files_say_what_they_skip_and_zip_bombs_are_refused() {
        let tmp = TempDir::new("readdoc-docx");
        let body = r#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>Hi</w:t></w:r></w:p></w:body></w:document>"#;
        let part =
            |t: &str| format!(r#"<w:ftr xmlns:w="w"><w:p><w:r><w:t>{t}</w:t></w:r></w:p></w:ftr>"#);
        zip_file(
            &tmp.path().join("a.docx"),
            &[
                (
                    "word/document.xml",
                    &body.replace("</w:body>", "<w:txbxContent/></w:body>"),
                ),
                ("word/footer1.xml", &part("Foot")),
                ("word/footnotes.xml", &part("A note")),
                ("word/header1.xml", "<w:hdr xmlns:w=\"w\"/>"),
            ],
        );
        let ctx = test_ctx(tmp.path());
        let out = ReadDoc(None)
            .call(json!({"path": "a.docx"}), &ctx)
            .await
            .unwrap();
        assert!(
            out.contains("Hi\n[footer] Foot\n[footnote] A note"),
            "{out}"
        );
        assert!(!out.contains("[header]"), "{out}");
        assert!(out.contains("[not read: text boxes]"), "{out}");
        // A part that declares a huge size (a few KB of zeros that unpack to 400 MB).
        let mut w =
            zip::ZipWriter::new(std::fs::File::create(tmp.path().join("bomb.docx")).unwrap());
        w.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated),
        )
        .unwrap();
        let zeros = vec![b'a'; 1 << 20];
        for _ in 0..(MAX_UNPACKED_BYTES >> 20) + 20 {
            w.write_all(&zeros).unwrap();
        }
        w.finish().unwrap();
        assert!(
            std::fs::metadata(tmp.path().join("bomb.docx"))
                .unwrap()
                .len()
                < MAX_DOC_BYTES
        );
        let e = ReadDoc(None)
            .call(json!({"path": "bomb.docx"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("would unpack"), "{e}");
    }

    #[tokio::test]
    async fn csv_and_wrong_files() {
        let tmp = TempDir::new("readdoc");
        let ws = tmp.path();
        std::fs::write(ws.join("t.csv"), "a,b\n1,\"x\ty\"\n").unwrap();
        std::fs::write(ws.join("notes.txt"), "hi").unwrap();
        std::fs::write(ws.join("fake.docx"), "not a zip").unwrap();
        std::fs::write(ws.join("fake.xlsx"), "not a zip").unwrap();
        std::fs::write(ws.join("fake.pdf"), "nope").unwrap();
        std::fs::write(ws.join("empty.csv"), "").unwrap();
        std::fs::write(ws.join("old.csv"), b"n\nCaf\xe9\n").unwrap();
        let ctx = test_ctx(ws);
        let tool = ReadDoc(None);
        let call = |p: &str| tool.call(json!({"path": p}), &ctx);
        let out = call("t.csv").await.unwrap();
        assert!(
            out.starts_with("--- sheet t.csv (2 rows × 2 cols) ---\na\tb\n1\tx y\n"),
            "{out}"
        );
        let old = call("old.csv").await.unwrap();
        assert!(old.contains("not UTF-8") && old.contains("Café"), "{old}");
        for (p, want) in [
            ("notes.txt", ".docx"),
            ("fake.docx", "not a Word document"),
            ("fake.xlsx", "could not open"),
            ("fake.pdf", "not a PDF"),
            ("missing.csv", "no such file"),
            ("../x.csv", ".."),
        ] {
            let e = call(p).await.unwrap_err().to_string();
            assert!(e.contains(want), "{p}: {e}");
        }
        assert_eq!(
            call("empty.csv").await.unwrap(),
            "(no text found in this document)"
        );
        // Every row is reachable by paging, however many there are.
        let rows: String = (0..5000).map(|i| format!("row number {i},x\n")).collect();
        std::fs::write(ws.join("long.csv"), rows).unwrap();
        let first = call("long.csv").await.unwrap();
        assert!(
            first.contains("call read_doc again with start_line="),
            "{first}"
        );
        let last = tool
            .call(json!({"path": "long.csv", "start_line": 5000}), &ctx)
            .await
            .unwrap();
        assert!(last.contains("row number 4999\tx"), "{last}");
        let spec = tool.spec();
        assert_eq!(spec.name, "read_doc");
        assert!(spec.description.len() < 380, "{}", spec.description.len());
        assert!(!tool.untrusted_for(&json!({"path": "~/Downloads/a.pdf"})));
        assert!(tool.spoken_hint(&json!({})).unwrap().contains("document"));
    }

    #[tokio::test]
    async fn a_sparse_sheet_is_not_made_dense() {
        let tmp = TempDir::new("readdoc-sparse");
        let mut book = rust_xlsxwriter::Workbook::new();
        let ws = book.add_worksheet();
        ws.write_string(0, 0, "x").unwrap();
        ws.write_string(1_048_575, 5, "z").unwrap();
        ws.write_string(1_048_575, 99, "y").unwrap(); // CV1048576
        ws.set_formula_result_default("");
        ws.write_formula(1, 0, "=A1&\"!\"").unwrap();
        book.save(tmp.path().join("sparse.xlsx")).unwrap();
        let ctx = test_ctx(tmp.path());
        let started = std::time::Instant::now();
        let out = ReadDoc(None)
            .call(json!({"path": "sparse.xlsx"}), &ctx)
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(
            out.starts_with("--- sheet Sheet1 (1048576 rows × 100 cols) ---\nx\n=A1&\"!\"\n"),
            "{out}"
        );
        assert!(out.contains("… 1048573 empty rows\n\t\t\t\t\tz\n"), "{out}");
        assert!(out.contains("… 40 more columns not shown"), "{out}");
    }

    const ODT_CONTENT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <office:automatic-styles><style:style xmlns:style="s" style:name="P1"/></office:automatic-styles>
  <office:body>
    <office:text>
      <text:tracked-changes><text:changed-region><text:deletion><text:p>deleted words</text:p></text:deletion></text:changed-region></text:tracked-changes>
      <text:h text:outline-level="2">Plan &amp; notes</text:h>
      <text:p>Hello   <text:span>big</text:span>
        world<text:s text:c="3"/>end<text:tab/>tab<text:line-break/>next line</text:p>
      <text:p>Footnote here<text:note text:note-class="footnote"><text:note-citation>1</text:note-citation><text:note-body><text:p>The note.</text:p></text:note-body></text:note>.</text:p>
      <text:list><text:list-item><text:p>first</text:p></text:list-item><text:list-item><text:p>second</text:p></text:list-item></text:list>
      <table:table><table:table-row><table:table-cell><text:p>a</text:p></table:table-cell><table:table-cell><text:p>b</text:p><text:p>b2</text:p></table:table-cell></table:table-row><table:table-row><table:table-cell><text:p>c</text:p></table:table-cell><table:table-cell/></table:table-row></table:table>
      <text:p><draw:frame><svg:title>Alt title</svg:title><draw:text-box><text:p>In a box</text:p></draw:text-box></draw:frame>Around</text:p>
      <text:p><office:annotation><dc:creator>Ann</dc:creator><text:p>A comment</text:p></office:annotation>Commented &#x65E5;&#26412;</text:p>
      <text:p text:style-name="P1"/>
      <text:p>&#x00E9;t&#xE9; d&#39;or</text:p>
    </office:text>
  </office:body>
</office:document-content>"#;

    #[test]
    fn odt_content_has_headings_lists_tables_and_notes_at_the_end() {
        let text = odt_content_text(ODT_CONTENT).unwrap();
        assert_eq!(
            text,
            "## Plan & notes\n\
             Hello big world   end\ttab\nnext line\n\
             Footnote here.\n\
             - first\n\
             - second\n\
             a\tb b2\n\
             c\t\n\
             In a box\n\
             Around\n\
             Commented \u{65e5}\u{672c}\n\
             \u{e9}t\u{e9} d'or\n\
             [footnote] The note.\n\
             [comment] A comment"
        );
        assert!(odt_content_text("<a><b></a>").is_err());
    }

    #[test]
    fn odt_date_and_title_fields_are_text_but_alt_text_is_not() {
        let xml = "<office:document-content><office:body><office:text>\
            <text:p>Due <text:date>3 December</text:date> for <text:title>The plan</text:title></text:p>\
            <text:p>Look<draw:frame><svg:title>alt</svg:title><svg:desc>more alt</svg:desc></draw:frame></text:p>\
            </office:text></office:body></office:document-content>";
        assert_eq!(
            odt_content_text(xml).unwrap(),
            "Due 3 December for The plan\nLook"
        );
    }

    /// Where there is no `textutil`: `.odt` and `.rtf` by Emily's own readers, and an honest
    /// answer for an old `.doc`.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn odt_rtf_and_old_doc_without_textutil() {
        let tmp = TempDir::new("readdoc-other");
        zip_file(
            &tmp.path().join("a.odt"),
            &[
                ("mimetype", "application/vnd.oasis.opendocument.text"),
                ("content.xml", ODT_CONTENT),
            ],
        );
        zip_file(&tmp.path().join("empty.odt"), &[("mimetype", "x")]);
        std::fs::write(tmp.path().join("not.odt"), "plain text").unwrap();
        std::fs::write(
            tmp.path().join("a.rtf"),
            r"{\rtf1\ansi{\fonttbl{\f0 Arial;}} Hello \b world\b0 .\par Caf\'e9}",
        )
        .unwrap();
        std::fs::write(tmp.path().join("fake.rtf"), "not rtf").unwrap();
        std::fs::write(tmp.path().join("old.doc"), b"\xD0\xCF\x11\xE0").unwrap();
        std::fs::write(tmp.path().join("rtf.doc"), r"{\rtf1 Saved as RTF}").unwrap();
        let ctx = test_ctx(tmp.path());
        let read = |p: &'static str| ReadDoc(None).call(json!({"path": p}), &ctx);
        let odt = read("a.odt").await.unwrap();
        assert!(odt.starts_with("## Plan & notes\nHello big world"), "{odt}");
        assert!(odt.contains("[footnote] The note."), "{odt}");
        let e = read("empty.odt").await.unwrap_err().to_string();
        assert!(e.contains("no content.xml"), "{e}");
        let e = read("not.odt").await.unwrap_err().to_string();
        assert!(e.contains("not a zip"), "{e}");
        let rtf = read("a.rtf").await.unwrap();
        assert!(rtf.contains("Hello world.\nCaf\u{e9}"), "{rtf}");
        assert!(!rtf.contains("Arial"), "{rtf}");
        let e = read("fake.rtf").await.unwrap_err().to_string();
        assert!(e.contains("not an RTF"), "{e}");
        let e = read("old.doc").await.unwrap_err().to_string();
        assert!(e.contains("save it as .docx"), "{e}");
        let rtf_doc = read("rtf.doc").await.unwrap();
        assert!(rtf_doc.contains("Saved as RTF"), "{rtf_doc}");
    }

    /// Needs macOS (`textutil`); writes and reads an RTF file.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn rtf_is_read_with_textutil() {
        let tmp = TempDir::new("readdoc-rtf");
        std::fs::write(
            tmp.path().join("a.rtf"),
            r"{\rtf1\ansi Hello \b world\b0 .}",
        )
        .unwrap();
        let ctx = test_ctx(tmp.path());
        let out = ReadDoc(None)
            .call(json!({"path": "a.rtf"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("Hello world."), "{out}");
    }
}
