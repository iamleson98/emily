//! `make_docx`: a Word document from Markdown. The model writes the content; this file gives
//! the look: A4 (or landscape), 2.5 cm margins, 11 pt Arial set everywhere a renderer might
//! look for a font, coloured headings, bordered full-width tables with a shaded header row and
//! padded cells, nested lists, quotes, real links, pictures scaled to the page, and page numbers
//! in the footer.
//!
//! Markdown: headings 1-3, paragraphs, bold, italic, strikethrough, inline code, code blocks,
//! bullet and numbered lists (two levels, numbered lists keep their first number), tables (with
//! column alignment), block quotes, links, pictures that are files in the workspace, and a
//! horizontal rule, which is a page break. Raw HTML is ignored except `<br>` and `<u>`; the
//! result says how many fragments were dropped.

use std::io::{Cursor, Read, Write};

use async_trait::async_trait;
use docx_rs::{
    AbstractNumbering, AlignmentType, BorderType, BreakType, Docx, Footer, Header, Hyperlink,
    HyperlinkType, IndentLevel, Level, LevelJc, LevelText, LineSpacing, NumberFormat, Numbering,
    NumberingId, PageMargin, PageNum, PageOrientationType, Paragraph, ParagraphBorder,
    ParagraphBorderPosition, ParagraphBorders, Pic, Run, RunFonts, Shading, ShdType,
    SpecialIndentType, Start, Style, StyleType, Table, TableCell, TableCellMargins,
    TableLayoutType, TableRow, WidthType,
};
use emily_llm::ToolSpec;
use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde_json::{Value, json};

use super::read::DocxShape;
use super::theme::{
    ACCENT, ACCENT_SOFT, BODY_FONT, CODE_FONT, EAST_ASIA_FONT, MUTED, TABLE_BORDER,
    TABLE_HEADER_FILL,
};
use super::{Check, MAX_INPUT_BYTES, Output, err, has_ext, read_input};
use crate::error::AgentError;
use crate::tools::file_ops::FileOps;
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext, opt_str_field};

/// Largest Markdown the tool accepts.
pub const MAX_MARKDOWN_BYTES: usize = 2 * 1024 * 1024;
/// Pictures in one document.
const MAX_IMAGES: usize = 50;
/// A4 in twentieths of a point.
const PAGE_LONG: u32 = 16838;
const PAGE_SHORT: u32 = 11906;
/// 2.5 cm.
const MARGIN: i32 = 1417;
/// A picture may be this tall in pixels (a page is about 930 px high), and a twip is 1/15 px.
const MAX_PICTURE_H: u32 = 880;
const TWIPS_PER_PIXEL: usize = 15;
/// Indent of one list level, and of a quote, in twips.
const LIST_INDENT: i32 = 720;
const HANGING: i32 = 360;
/// Numbering ids (the library's own default list is id 1): bullets share one; each numbered
/// list gets its own so it starts at its own number.
const BULLET_ID: usize = 2;
const FIRST_NUMBERED_ID: usize = 3;
const LIST_LEVELS: usize = 2;
/// Table columns share the width by the length of their text, between these many characters.
const MIN_COLUMN_CHARS: usize = 6;
const MAX_COLUMN_CHARS: usize = 40;
/// No column is narrower than this (twips).
const MIN_COLUMN_TWIPS: usize = 700;
/// Cell padding (twips).
const CELL_PAD_V: usize = 60;
const CELL_PAD_H: usize = 100;
/// Longest header text.
const MAX_HEADER_CHARS: usize = 200;
/// A first paragraph this short, with these marks, is a CV's contact line.
const MAX_CONTACT_CHARS: usize = 200;
/// Digits that make a line look like a phone number.
const PHONE_DIGITS: usize = 7;

/// A look of the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocStyle {
    Report,
    Letter,
    Cv,
}

/// Sizes in half-points and spacing in twips for one look.
struct Look {
    h1: usize,
    h2: usize,
    h3: usize,
    after: u32,
    line: i32,
}

impl DocStyle {
    fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "report" => Self::Report,
            "letter" => Self::Letter,
            "cv" => Self::Cv,
            _ => return None,
        })
    }

    fn look(self) -> Look {
        match self {
            Self::Report => Look {
                h1: 36,
                h2: 28,
                h3: 24,
                after: 120,
                line: 276,
            },
            Self::Letter => Look {
                h1: 26,
                h2: 24,
                h3: 22,
                after: 160,
                line: 288,
            },
            Self::Cv => Look {
                h1: 52,
                h2: 24,
                h3: 22,
                after: 40,
                line: 252,
            },
        }
    }
}

/// The fonts of every run: set on each of them (and in the defaults and styles), because a
/// renderer that does not find them everywhere falls back to a serif font.
fn fonts() -> RunFonts {
    RunFonts::new()
        .ascii(BODY_FONT)
        .hi_ansi(BODY_FONT)
        .east_asia(EAST_ASIA_FONT)
        .cs(BODY_FONT)
}

fn code_fonts() -> RunFonts {
    RunFonts::new()
        .ascii(CODE_FONT)
        .hi_ansi(CODE_FONT)
        .east_asia(CODE_FONT)
        .cs(CODE_FONT)
}

/// A plain run of text in the body font.
fn text_run(text: impl Into<String>) -> Run {
    Run::new().add_text(text).fonts(fonts())
}

/// One block of the document body (a short-lived list, so the size gap does not matter).
#[allow(clippy::large_enum_variant)]
enum Block {
    Para(Paragraph),
    Table(Table),
}

/// What the text collected so far will become.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Body,
    Heading(u8),
    Item { level: usize, num_id: usize },
    Continued { level: usize },
    Quote,
}

struct ListState {
    num_id: usize,
    /// The item's first paragraph (with the bullet) is done.
    emitted: bool,
}

/// A cell of a table being collected.
struct CellParts {
    paragraphs: Vec<Paragraph>,
    header: bool,
    /// Characters of text, for the column's share of the width.
    chars: usize,
}

struct TableState {
    rows: Vec<Vec<CellParts>>,
    current: Vec<CellParts>,
    paragraphs: Vec<Paragraph>,
    header: bool,
    aligns: Vec<Alignment>,
}

/// A piece of the paragraph being collected (short-lived, so the size gap does not matter).
#[allow(clippy::large_enum_variant)]
enum Inline {
    Run(Run),
    Link(String, Vec<Run>),
}

/// What a conversion produced.
struct Built {
    bytes: Vec<u8>,
    words: usize,
    headings: usize,
    tables: usize,
    pictures: usize,
    notes: Vec<String>,
}

type PictureLoader<'a> = Box<dyn FnMut(&str) -> Result<Vec<u8>, AgentError> + 'a>;

struct Converter<'a> {
    style: DocStyle,
    /// Text width in twips and the widest picture in pixels (they depend on the orientation).
    text_width: usize,
    blocks: Vec<Block>,
    runs: Vec<Inline>,
    bold: u32,
    italic: u32,
    strike: u32,
    underline: u32,
    quote: u32,
    heading: Option<u8>,
    lists: Vec<ListState>,
    numbering: Vec<(AbstractNumbering, Numbering)>,
    next_numbered: usize,
    table: Option<TableState>,
    code: Option<String>,
    /// Inside a picture: the alt text is not shown.
    in_image: Option<String>,
    image_url: Option<String>,
    /// The link being collected: its address and runs.
    link: Option<(String, Vec<Run>)>,
    /// Where the empty paragraph after the last list is (dropped if another list follows).
    list_spacer: Option<usize>,
    /// A page break is waiting for the next paragraph.
    page_break_pending: bool,
    /// A CV's name was just written: the next paragraph may be the contact line.
    after_name: bool,
    headings: usize,
    words: usize,
    tables: usize,
    images: usize,
    dropped_html: usize,
    has_jpeg: bool,
    notes: Vec<String>,
    load: PictureLoader<'a>,
}

fn level_def(level: usize, ordered: bool, first: u64) -> Level {
    let (format, text) = if ordered {
        (
            if level == 0 { "decimal" } else { "lowerLetter" },
            format!("%{}.", level + 1),
        )
    } else {
        ("bullet", if level == 0 { "•" } else { "–" }.to_owned())
    };
    let left = LIST_INDENT * (level as i32 + 1);
    // Only the first level starts at the given number.
    let start = if level == 0 { first as usize } else { 1 };
    Level::new(
        level,
        Start::new(start),
        NumberFormat::new(format),
        LevelText::new(text),
        LevelJc::new("left"),
    )
    .indent(
        Some(left),
        Some(SpecialIndentType::Hanging(HANGING)),
        None,
        None,
    )
}

fn abstract_numbering(id: usize, ordered: bool, first: u64) -> AbstractNumbering {
    (0..LIST_LEVELS).fold(AbstractNumbering::new(id), |a, l| {
        a.add_level(level_def(l, ordered, first))
    })
}

/// A thin line under a paragraph (the divider under a title block, a CV section heading).
fn bottom_border(color: u32, size: usize) -> ParagraphBorder {
    ParagraphBorder::new(ParagraphBorderPosition::Bottom)
        .val(BorderType::Single)
        .size(size)
        .space(1)
        .color(hex(color))
}

/// Only a line under the paragraph (the library's default borders put a box around it).
fn bottom_only(color: u32, size: usize) -> ParagraphBorders {
    ParagraphBorders::with_empty().set(bottom_border(color, size))
}

/// An empty paragraph with a line under it.
fn divider() -> Paragraph {
    let mut p = Paragraph::new()
        .size(4)
        .line_spacing(LineSpacing::new().before(0).after(160));
    p.property = p.property.set_borders(bottom_only(ACCENT, 8));
    p
}

/// Whether a line looks like the contact details under a CV's name.
fn looks_like_contact(line: &str) -> bool {
    let l = line.trim();
    !l.is_empty()
        && l.chars().count() <= MAX_CONTACT_CHARS
        && !l.starts_with(['#', '-', '*', '>', '|'])
        && (l.contains('@')
            || l.contains("http")
            || l.contains(" | ")
            || l.contains(" · ")
            || l.chars().filter(char::is_ascii_digit).count() >= PHONE_DIGITS)
}

/// Share `total` twips among columns by the length of their text.
fn column_widths(chars: &[usize], total: usize) -> Vec<usize> {
    let weights: Vec<usize> = chars
        .iter()
        .map(|c| (*c).clamp(MIN_COLUMN_CHARS, MAX_COLUMN_CHARS))
        .collect();
    let sum: usize = weights.iter().sum::<usize>().max(1);
    let mut widths: Vec<usize> = weights
        .iter()
        .map(|w| (total * w / sum).max(MIN_COLUMN_TWIPS))
        .collect();
    // Back to the full width after the minimum was applied, the last column taking the rounding.
    let have: usize = widths.iter().sum();
    if have != total && !widths.is_empty() {
        for w in &mut widths {
            *w = *w * total / have;
        }
        let rest = total.saturating_sub(widths.iter().sum::<usize>() - widths[widths.len() - 1]);
        let last = widths.len() - 1;
        widths[last] = rest;
    }
    widths
}

impl<'a> Converter<'a> {
    fn new(style: DocStyle, text_width: usize, load: PictureLoader<'a>) -> Self {
        Self {
            style,
            text_width,
            blocks: Vec::new(),
            runs: Vec::new(),
            bold: 0,
            italic: 0,
            strike: 0,
            underline: 0,
            quote: 0,
            heading: None,
            lists: Vec::new(),
            numbering: vec![(
                abstract_numbering(BULLET_ID, false, 1),
                Numbering::new(BULLET_ID, BULLET_ID),
            )],
            next_numbered: FIRST_NUMBERED_ID,
            table: None,
            code: None,
            in_image: None,
            image_url: None,
            link: None,
            page_break_pending: false,
            list_spacer: None,
            after_name: false,
            headings: 0,
            words: 0,
            tables: 0,
            images: 0,
            dropped_html: 0,
            has_jpeg: false,
            notes: Vec::new(),
            load,
        }
    }

    fn kind(&mut self) -> Kind {
        if let Some(h) = self.heading {
            return Kind::Heading(h);
        }
        let level = self.lists.len().saturating_sub(1).min(LIST_LEVELS - 1);
        if let Some(list) = self.lists.last_mut() {
            return if list.emitted {
                Kind::Continued { level }
            } else {
                list.emitted = true;
                Kind::Item {
                    level,
                    num_id: list.num_id,
                }
            };
        }
        if self.quote > 0 {
            Kind::Quote
        } else {
            Kind::Body
        }
    }

    /// The text collected so far becomes a paragraph (or a paragraph of the open table cell).
    fn flush(&mut self) {
        if self.runs.is_empty() {
            return;
        }
        let inlines = std::mem::take(&mut self.runs);
        let mut p = Paragraph::new();
        for inline in inlines {
            p = match inline {
                Inline::Run(r) => p.add_run(r),
                Inline::Link(url, runs) => {
                    let mut link = Hyperlink::new(url, HyperlinkType::External);
                    for r in runs {
                        link = link.add_run(r);
                    }
                    p.add_hyperlink(link)
                }
            };
        }
        if let Some(t) = &mut self.table {
            let align = match t.aligns.get(t.current.len()) {
                Some(Alignment::Center) => Some(AlignmentType::Center),
                Some(Alignment::Right) => Some(AlignmentType::Right),
                _ => None,
            };
            t.paragraphs.push(match align {
                Some(a) => p.align(a),
                None => p,
            });
            return;
        }
        let kind = self.kind();
        // A CV's contact line, right under the name, then the divider.
        if std::mem::take(&mut self.after_name) {
            if kind == Kind::Body && looks_like_contact(&p.raw_text()) {
                self.blocks.push(Block::Para(
                    p.size(20)
                        .color(MUTED)
                        .line_spacing(LineSpacing::new().before(0).after(60)),
                ));
                self.blocks.push(Block::Para(divider()));
                return;
            }
            self.blocks.push(Block::Para(divider()));
        }
        let mut p = match kind {
            Kind::Body => p,
            Kind::Heading(n) => p.style(&format!("Heading{n}")).keep_next(true),
            Kind::Item { level, num_id } => {
                p.numbering(NumberingId::new(num_id), IndentLevel::new(level))
            }
            Kind::Continued { level } => {
                p.indent(Some(LIST_INDENT * (level as i32 + 1)), None, None, None)
            }
            Kind::Quote => p.indent(Some(LIST_INDENT), None, None, None),
        };
        if std::mem::take(&mut self.page_break_pending) {
            p = p.page_break_before(true);
        }
        self.blocks.push(Block::Para(p));
    }

    fn run(&self, text: &str) -> Run {
        let mut r = text_run(text);
        let header = self.table.as_ref().is_some_and(|t| t.header);
        if self.bold > 0 || header {
            r = r.bold();
        }
        if self.italic > 0 || self.quote > 0 {
            r = r.italic();
        }
        if self.strike > 0 {
            r = r.strike();
        }
        if self.underline > 0 {
            r = r.underline("single");
        }
        if self.link.is_some() {
            r = r.color("0563C1").underline("single");
        } else if self.quote > 0 {
            r = r.color(MUTED);
        }
        r
    }

    fn push_run(&mut self, run: Run) {
        match &mut self.link {
            Some((_, runs)) => runs.push(run),
            None => self.runs.push(Inline::Run(run)),
        }
    }

    fn text(&mut self, text: &str) {
        if let Some(alt) = &mut self.in_image {
            alt.push_str(text);
            return;
        }
        if let Some(code) = &mut self.code {
            code.push_str(text);
            return;
        }
        self.words += text.split_whitespace().count();
        let run = self.run(text);
        self.push_run(run);
    }

    fn code_run(&self, text: &str) -> Run {
        Run::new()
            .add_text(text)
            .fonts(code_fonts())
            .size(20)
            .shading(Shading::new().shd_type(ShdType::Clear).fill("F2F2F2"))
    }

    fn start_list(&mut self, first: Option<u64>) {
        self.flush();
        // Two lists in a row: no air between them.
        if self.lists.is_empty() && self.list_spacer == self.blocks.len().checked_sub(1) {
            self.blocks.pop();
        }
        self.list_spacer = None;
        let num_id = match first {
            Some(n) => {
                let id = self.next_numbered;
                self.next_numbered += 1;
                self.numbering
                    .push((abstract_numbering(id, true, n), Numbering::new(id, id)));
                id
            }
            None => BULLET_ID,
        };
        self.lists.push(ListState {
            num_id,
            emitted: false,
        });
    }

    fn picture(&mut self, url: &str, alt: &str) {
        let fail = |this: &mut Self, why: &str| {
            this.notes
                .push(format!("picture \"{url}\" was left out: {why}."));
            let shown = if alt.is_empty() { url } else { alt };
            let run = text_run(format!("[picture: {shown}]"))
                .italic()
                .color(MUTED);
            this.push_run(run);
        };
        if self.images >= MAX_IMAGES {
            return fail(
                self,
                &format!("a document holds at most {MAX_IMAGES} pictures"),
            );
        }
        if url.contains("://") || url.starts_with("data:") {
            return fail(self, "only picture files in the workspace can be used");
        }
        let bytes = match (self.load)(url) {
            Ok(b) => b,
            Err(e) => return fail(self, &e.to_string()),
        };
        let Some((w, h)) = picture_size(&bytes) else {
            return fail(self, "it is not a PNG or JPEG picture");
        };
        let (w, h) = fit_picture(w, h, (self.text_width / TWIPS_PER_PIXEL) as u32);
        self.images += 1;
        self.has_jpeg |= bytes.starts_with(&[0xFF, 0xD8]);
        let run = Run::new().add_image(Pic::new_with_dimensions(bytes, w, h));
        self.push_run(run);
    }

    fn end_cell(&mut self) {
        self.flush();
        let Some(t) = &mut self.table else { return };
        let paragraphs = std::mem::take(&mut t.paragraphs);
        let chars = paragraphs
            .iter()
            .map(|p| p.raw_text().chars().count())
            .sum();
        t.current.push(CellParts {
            paragraphs,
            header: t.header,
            chars,
        });
    }

    fn end_row(&mut self) {
        if let Some(t) = &mut self.table {
            let cells = std::mem::take(&mut t.current);
            if !cells.is_empty() {
                t.rows.push(cells);
            }
        }
    }

    fn end_table(&mut self) {
        let Some(t) = self.table.take() else { return };
        let columns = t
            .aligns
            .len()
            .max(t.rows.iter().map(Vec::len).max().unwrap_or(1))
            .max(1);
        let mut longest = vec![0usize; columns];
        for row in &t.rows {
            for (c, cell) in row.iter().enumerate() {
                longest[c] = longest[c].max(cell.chars);
            }
        }
        let widths = column_widths(&longest, self.text_width);
        let mut borders = docx_rs::TableBorders::new();
        for pos in [
            docx_rs::TableBorderPosition::Top,
            docx_rs::TableBorderPosition::Bottom,
            docx_rs::TableBorderPosition::Left,
            docx_rs::TableBorderPosition::Right,
            docx_rs::TableBorderPosition::InsideH,
            docx_rs::TableBorderPosition::InsideV,
        ] {
            borders = borders.set(docx_rs::TableBorder::new(pos).color(TABLE_BORDER).size(4));
        }
        let rows: Vec<TableRow> = t
            .rows
            .into_iter()
            .map(|row| {
                let cells = (0..columns)
                    .map(|c| {
                        let mut cell = TableCell::new().width(widths[c], WidthType::Dxa);
                        let parts = row.get(c);
                        if parts.is_some_and(|p| p.header) {
                            cell = cell.shading(
                                Shading::new()
                                    .shd_type(ShdType::Clear)
                                    .fill(TABLE_HEADER_FILL),
                            );
                        }
                        let paras = parts.map_or(Vec::new(), |p| p.paragraphs.clone());
                        if paras.is_empty() {
                            cell = cell.add_paragraph(Paragraph::new());
                        }
                        for p in paras {
                            cell = cell.add_paragraph(p);
                        }
                        cell
                    })
                    .collect();
                TableRow::new(cells)
            })
            .collect();
        let table = Table::new(rows)
            .set_grid(widths)
            .width(5000, WidthType::Pct)
            .layout(TableLayoutType::Fixed)
            .margins(
                TableCellMargins::new()
                    .margin_top(CELL_PAD_V, WidthType::Dxa)
                    .margin_bottom(CELL_PAD_V, WidthType::Dxa)
                    .margin_left(CELL_PAD_H, WidthType::Dxa)
                    .margin_right(CELL_PAD_H, WidthType::Dxa),
            )
            .set_borders(borders);
        self.blocks.push(Block::Table(table));
        // A paragraph between a table and what follows (Word needs one) that also gives air.
        self.blocks.push(Block::Para(Paragraph::new()));
        self.tables += 1;
    }

    fn html(&mut self, html: &str) {
        let tag = html.trim().to_ascii_lowercase();
        match tag.as_str() {
            "<br>" | "<br/>" | "<br />" => {
                self.push_run(Run::new().add_break(BreakType::TextWrapping));
            }
            "<u>" => self.underline += 1,
            "</u>" => self.underline = self.underline.saturating_sub(1),
            "" => {}
            _ => self.dropped_html += 1,
        }
    }

    fn event(&mut self, ev: Event<'_>) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(c) => {
                if self.in_image.is_none() {
                    self.words += c.split_whitespace().count();
                    let run = self.code_run(&c);
                    self.push_run(run);
                }
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.push_run(Run::new().add_break(BreakType::TextWrapping)),
            Event::Html(h) | Event::InlineHtml(h) => self.html(&h),
            Event::Rule => {
                self.flush();
                self.page_break_pending = true;
            }
            Event::TaskListMarker(done) => self.text(if done { "☑ " } else { "☐ " }),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.flush(),
            Tag::Heading { level, .. } => {
                self.flush();
                self.heading = Some(match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    _ => 3,
                });
                self.headings += 1;
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.quote += 1;
            }
            Tag::CodeBlock(_) => {
                self.flush();
                self.code = Some(String::new());
            }
            Tag::List(first) => self.start_list(first),
            Tag::Item => {
                self.flush();
                if let Some(l) = self.lists.last_mut() {
                    l.emitted = false;
                }
            }
            Tag::Table(aligns) => {
                self.flush();
                if std::mem::take(&mut self.page_break_pending) {
                    // A table cannot carry "page break before": a break paragraph does it.
                    self.blocks.push(Block::Para(
                        Paragraph::new().add_run(Run::new().add_break(BreakType::Page)),
                    ));
                }
                self.table = Some(TableState {
                    rows: Vec::new(),
                    current: Vec::new(),
                    paragraphs: Vec::new(),
                    header: false,
                    aligns,
                });
            }
            Tag::TableHead => {
                if let Some(t) = &mut self.table {
                    t.header = true;
                }
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => {
                let url = dest_url.to_string();
                let ok = ["http://", "https://", "mailto:"]
                    .iter()
                    .any(|s| url.to_ascii_lowercase().starts_with(s));
                if ok {
                    self.link = Some((url, Vec::new()));
                } else if !url.is_empty() && !url.starts_with('#') {
                    self.notes.push(format!(
                        "the link to \"{url}\" was kept as text (only web and mail links are made)."
                    ));
                }
            }
            Tag::Image { dest_url, .. } => {
                self.in_image = Some(String::new());
                self.image_url = Some(dest_url.to_string());
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Item => self.flush(),
            TagEnd::Heading(_) => {
                let level = self.heading;
                self.flush();
                self.heading = None;
                // A CV's name: the contact line and a divider come next.
                if self.style == DocStyle::Cv && level == Some(1) && self.headings == 1 {
                    self.after_name = true;
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    for line in code.trim_end_matches('\n').split('\n') {
                        let run = self.code_run(line);
                        let mut p = Paragraph::new().add_run(run);
                        if std::mem::take(&mut self.page_break_pending) {
                            p = p.page_break_before(true);
                        }
                        self.blocks.push(Block::Para(p));
                    }
                }
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    // Air after a list.
                    self.blocks.push(Block::Para(Paragraph::new()));
                    self.list_spacer = Some(self.blocks.len() - 1);
                }
            }
            TagEnd::TableCell => self.end_cell(),
            TagEnd::TableHead => {
                self.end_row();
                if let Some(t) = &mut self.table {
                    t.header = false;
                }
            }
            TagEnd::TableRow => self.end_row(),
            TagEnd::Table => self.end_table(),
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => {
                if let Some((url, runs)) = self.link.take() {
                    if runs.is_empty() {
                        // An empty link: show the address.
                        let run = text_run(&url).color("0563C1").underline("single");
                        self.runs.push(Inline::Link(url, vec![run]));
                    } else {
                        self.runs.push(Inline::Link(url, runs));
                    }
                }
            }
            TagEnd::Image => {
                let alt = self.in_image.take().unwrap_or_default();
                if let Some(url) = self.image_url.take() {
                    self.picture(&url, &alt);
                }
            }
            _ => {}
        }
    }
}

/// Width and height in pixels of a PNG or JPEG; `None` for anything else.
fn picture_size(b: &[u8]) -> Option<(u32, u32)> {
    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let be32 = |at: usize| {
        b.get(at..at + 4)
            .map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
    };
    let be16 = |at: usize| {
        b.get(at..at + 2)
            .map(|x| u32::from(u16::from_be_bytes([x[0], x[1]])))
    };
    let size = if b.starts_with(PNG) {
        (be32(16)?, be32(20)?)
    } else if b.starts_with(&[0xFF, 0xD8]) {
        // Walk the segments to the first "start of frame".
        let mut at = 2;
        loop {
            while *b.get(at)? != 0xFF {
                at += 1;
            }
            let marker = *b.get(at + 1)?;
            match marker {
                0xFF => at += 1,
                0x01 | 0xD0..=0xD9 => at += 2,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                    break (be16(at + 7)?, be16(at + 5)?);
                }
                _ => at += 2 + usize::try_from(be16(at + 2)?).ok()?,
            }
        }
    } else {
        return None;
    };
    (size.0 > 0 && size.1 > 0).then_some(size)
}

/// A picture of `w` x `h` pixels made to fit `max_w` pixels and a page's height, never larger
/// than it is.
fn fit_picture(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    let scale = (f64::from(max_w) / f64::from(w))
        .min(f64::from(MAX_PICTURE_H) / f64::from(h))
        .min(1.0);
    (
        ((f64::from(w) * scale).round() as u32).max(1),
        ((f64::from(h) * scale).round() as u32).max(1),
    )
}

fn hex(color: u32) -> String {
    format!("{color:06X}")
}

/// The heading and title styles of `style`.
fn with_styles(docx: Docx, style: DocStyle) -> Docx {
    let look = style.look();
    let heading = |id: &str, name: &str, size: usize, color: u32, before: u32, after: u32| {
        Style::new(id, StyleType::Paragraph)
            .name(name)
            .based_on("Normal")
            .next("Normal")
            .fonts(fonts())
            .size(size)
            .bold()
            .color(hex(color))
            .line_spacing(LineSpacing::new().before(before).after(after))
    };
    let (b1, b2, b3) = if style == DocStyle::Cv {
        (0, 200, 120)
    } else {
        (360, 280, 200)
    };
    let mut h2 = heading("Heading2", "heading 2", look.h2, ACCENT, b2, 80).outline_lvl(1);
    if style == DocStyle::Cv {
        // CV sections: a thin line under each heading.
        h2.paragraph_property = h2.paragraph_property.set_borders(bottom_only(ACCENT, 6));
    }
    docx.add_style(heading("Title", "Title", 52, ACCENT, 0, 120))
        .add_style(heading("Heading1", "heading 1", look.h1, ACCENT, b1, 120).outline_lvl(0))
        .add_style(h2)
        .add_style(heading("Heading3", "heading 3", look.h3, ACCENT_SOFT, b3, 60).outline_lvl(2))
}

/// What to build: the content and how it looks.
struct Spec {
    markdown: String,
    title: Option<String>,
    subtitle: Option<String>,
    style: DocStyle,
    landscape: bool,
    header: Option<String>,
}

/// The date line of letters and reports.
fn date_line() -> String {
    chrono::Local::now().format("%-d %B %Y").to_string()
}

/// Turn the content into a Word file.
fn build(spec: Spec, load: PictureLoader<'_>) -> Result<Built, AgentError> {
    let (long, short) = (PAGE_LONG, PAGE_SHORT);
    let (page_w, page_h) = if spec.landscape {
        (long, short)
    } else {
        (short, long)
    };
    let text_width = page_w as usize - 2 * MARGIN as usize;
    let style = spec.style;
    let mut conv = Converter::new(style, text_width, load);
    let title = spec
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let sub = spec
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    match (style, title) {
        (DocStyle::Report, Some(t)) => {
            conv.blocks.push(Block::Para(
                Paragraph::new().style("Title").add_run(text_run(t)),
            ));
            let line = sub.map_or_else(date_line, |s| format!("{s}  ·  {}", date_line()));
            conv.blocks.push(Block::Para(
                Paragraph::new().add_run(text_run(line).color(MUTED)),
            ));
            conv.blocks.push(Block::Para(divider()));
            conv.words += t.split_whitespace().count();
        }
        (DocStyle::Cv, Some(t)) => {
            conv.blocks.push(Block::Para(
                Paragraph::new().style("Heading1").add_run(text_run(t)),
            ));
            conv.headings += 1;
            conv.words += t.split_whitespace().count();
            match sub {
                Some(s) => {
                    conv.words += s.split_whitespace().count();
                    conv.blocks.push(Block::Para(
                        Paragraph::new()
                            .size(20)
                            .line_spacing(LineSpacing::new().before(0).after(60))
                            .add_run(text_run(s).color(MUTED).size(20)),
                    ));
                    conv.blocks.push(Block::Para(divider()));
                }
                // The first paragraph may be the contact line.
                None => conv.after_name = true,
            }
        }
        _ => {}
    }
    if style == DocStyle::Letter {
        conv.blocks.push(Block::Para(
            Paragraph::new()
                .align(AlignmentType::Right)
                .add_run(text_run(date_line())),
        ));
    }
    for ev in Parser::new_ext(
        &spec.markdown,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
    ) {
        conv.event(ev);
    }
    conv.flush();
    let look = style.look();
    let footer = Footer::new().add_paragraph(
        Paragraph::new()
            .align(AlignmentType::Center)
            .add_run(text_run("Page ").color(MUTED).size(18))
            .add_page_num(PageNum::new()),
    );
    let mut docx = Docx::new()
        .page_size(page_w, page_h)
        .page_margin(
            PageMargin::new()
                .top(MARGIN)
                .bottom(MARGIN)
                .left(MARGIN)
                .right(MARGIN),
        )
        .default_fonts(fonts())
        .default_size(22)
        .default_line_spacing(LineSpacing::new().after(look.after).line(look.line))
        .footer(footer);
    if spec.landscape {
        docx = docx.page_orient(PageOrientationType::Landscape);
    }
    if let Some(h) = spec
        .header
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        docx = docx.header(
            Header::new().add_paragraph(
                Paragraph::new()
                    .align(AlignmentType::Right)
                    .add_run(text_run(h).color(MUTED).size(18)),
            ),
        );
    }
    docx = with_styles(docx, style);
    for (abstract_def, num) in std::mem::take(&mut conv.numbering) {
        docx = docx.add_abstract_numbering(abstract_def).add_numbering(num);
    }
    for block in std::mem::take(&mut conv.blocks) {
        docx = match block {
            Block::Para(p) => docx.add_paragraph(p),
            Block::Table(t) => docx.add_table(t),
        };
    }
    let mut buf = Cursor::new(Vec::new());
    docx.build()
        .pack(&mut buf)
        .map_err(|e| err(format!("could not build the document: {e}")))?;
    let mut bytes = buf.into_inner();
    if conv.has_jpeg {
        bytes = fix_jpegs(bytes)?;
    }
    let mut notes = conv.notes;
    if conv.dropped_html > 0 {
        notes.push(format!(
            "{} raw HTML fragment{} ignored (only <br> and <u> work).",
            conv.dropped_html,
            if conv.dropped_html == 1 {
                " was"
            } else {
                "s were"
            }
        ));
    }
    Ok(Built {
        bytes,
        words: conv.words,
        headings: conv.headings,
        tables: conv.tables,
        pictures: conv.images,
        notes,
    })
}

/// The library stores every picture as `.png`. A JPEG stored under that name is rewritten to
/// `.jpeg` (the part, its relationship and the content type), so Word, Pages and others read it
/// by what it is.
fn fix_jpegs(bytes: Vec<u8>) -> Result<Vec<u8>, AgentError> {
    let bad = |e: &dyn std::fmt::Display| err(format!("could not finish the document: {e}"));
    let mut input = zip::ZipArchive::new(Cursor::new(&bytes[..])).map_err(|e| bad(&e))?;
    let mut renames: Vec<(String, String)> = Vec::new();
    for i in 0..input.len() {
        let mut entry = input.by_index(i).map_err(|e| bad(&e))?;
        let name = entry.name().map(|n| n.into_owned()).unwrap_or_default();
        if entry.is_dir() || !name.starts_with("word/media/") {
            continue;
        }
        let mut head = [0u8; 2];
        if entry.read_exact(&mut head).is_ok() && head == [0xFF, 0xD8] {
            let new = match name.rsplit_once('.') {
                Some((stem, _)) => format!("{stem}.jpeg"),
                None => format!("{name}.jpeg"),
            };
            renames.push((name, new));
        }
    }
    if renames.is_empty() {
        return Ok(bytes);
    }
    let base = |n: &str| n.rsplit('/').next().unwrap_or(n).to_owned();
    let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for i in 0..input.len() {
        let mut entry = input.by_index(i).map_err(|e| bad(&e))?;
        let name = entry.name().map(|n| n.into_owned()).unwrap_or_default();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).map_err(|e| bad(&e))?;
        let mut target = name.clone();
        if let Some((_, new)) = renames.iter().find(|(old, _)| *old == name) {
            target = new.clone();
        } else if name == "word/_rels/document.xml.rels" || name == "[Content_Types].xml" {
            let mut text = String::from_utf8_lossy(&data).into_owned();
            if name.starts_with("word/") {
                for (old, new) in &renames {
                    text = text.replace(
                        &format!("media/{}", base(old)),
                        &format!("media/{}", base(new)),
                    );
                }
            } else if !text.contains("Extension=\"jpeg\"") {
                text = text.replacen(
                    "</Types>",
                    "<Default ContentType=\"image/jpeg\" Extension=\"jpeg\" /></Types>",
                    1,
                );
            }
            data = text.into_bytes();
        }
        out.start_file(target, options).map_err(|e| bad(&e))?;
        out.write_all(&data).map_err(|e| bad(&e))?;
    }
    Ok(out.finish().map_err(|e| bad(&e))?.into_inner())
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// "480 words, 5 headings, 2 tables" (nothing is said about what there is none of).
fn describe_counts(words: usize, headings: usize, tables: usize) -> String {
    let mut parts = vec![plural(words, "word")];
    if headings > 0 {
        parts.push(plural(headings, "heading"));
    }
    if tables > 0 {
        parts.push(plural(tables, "table"));
    }
    parts.join(", ")
}

/// "480 words, 5 headings, 2 tables, 1 picture".
fn describe(b: &Built) -> String {
    let mut text = describe_counts(b.words, b.headings, b.tables);
    if b.pictures > 0 {
        text.push_str(&format!(", {}", plural(b.pictures, "picture")));
    }
    text
}

/// Open the saved file again and compare what is in it with what was written: the headings and
/// tables the Markdown had, and exactly the paragraphs and words of the document that was built
/// (counted the same way, from the same XML, before it was saved).
pub(super) fn check_saved(
    full: &std::path::Path,
    (headings, tables): (usize, usize),
    written: &DocxShape,
) -> Check {
    let found = super::read::docx_shape(full).map_err(|e| format!("it does not open: {e}"))?;
    if found.headings != headings || found.tables != tables {
        return Err(format!(
            "it opens, but holds {} headings and {} tables where {headings} and {tables} were written",
            found.headings, found.tables
        ));
    }
    if found != *written {
        return Err(format!(
            "it opens, but holds {} paragraphs and {} words where {} and {} were written",
            found.paragraphs, found.words, written.paragraphs, written.words
        ));
    }
    Ok(format!(
        "opens, {}",
        describe_counts(found.words, found.headings, found.tables)
    ))
}

/// Makes a Word document in the workspace (or, with [`FileOps`], under the home folder).
pub struct MakeDocx(pub(crate) Option<FileOps>);

#[async_trait]
impl Tool for MakeDocx {
    fn sensitive(&self) -> bool {
        true
    }

    fn sensitive_for(&self, input: &Value) -> bool {
        self.stays_in_workspace(input)
    }

    fn stays_in_workspace(&self, input: &Value) -> bool {
        self.0.is_none()
            || input
                .get("path")
                .and_then(Value::as_str)
                .is_none_or(crate::tools::platform_paths::is_workspace_relative)
    }

    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn confirm_summary(&self, input: &Value) -> Option<String> {
        let content = input.get("markdown").is_some() || input.get("markdown_path").is_some();
        super::summary_for(input, "a Word document", content)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "make_docx".into(),
            description: "Make a Word document (.docx) from Markdown. You write content and \
                 structure; code styles it (A4, fonts, coloured headings, tables, page numbers). \
                 Markdown: # to ### headings, **bold**, *italic*, [links](https://..), lists (two \
                 levels), tables, > quotes, --- for a page break, ![](picture.png) for a PNG or \
                 JPEG in the workspace. `style`: report (default; `title` adds a title block), \
                 letter (date line, no title), cv (`title` is the name, `subtitle` or the first \
                 paragraph is the contact line). Also `landscape`, `header` text. Write the whole \
                 document in this one call; `markdown_path` (a .md file) only for a very long \
                 one. A bare name like cv.docx saves in the workspace folder. Never replaces a \
                 file unless `overwrite` is true. The tool opens the saved file again and says \
                 what it found: no need to read it back."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Where to save it, ending in .docx."},
                    "markdown": {"type": "string", "description": "The content (short documents). Not with markdown_path."},
                    "markdown_path": {"type": "string", "description": "A .md file with the content. Not with markdown."},
                    "title": {"type": "string"},
                    "subtitle": {"type": "string", "description": "Under the title (a CV's contact line)."},
                    "style": {"type": "string", "enum": ["report", "letter", "cv"]},
                    "landscape": {"type": "boolean"},
                    "header": {"type": "string", "description": "Small text at the top of every page."},
                    "overwrite": {"type": "boolean", "description": "Replace an existing file (default false)."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Making the document.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let path = crate::tools::str_field(&input, "path")?;
        if !has_ext(path, &["docx"]) {
            return Err(err("the file name must end in .docx"));
        }
        let style = match opt_str_field(&input, "style") {
            None => DocStyle::Report,
            Some(s) => DocStyle::parse(s)
                .ok_or_else(|| err(format!("style \"{s}\" is not one of report, letter, cv")))?,
        };
        let markdown = match (
            opt_str_field(&input, "markdown"),
            opt_str_field(&input, "markdown_path"),
        ) {
            (Some(_), Some(_)) => {
                return Err(err("give either `markdown` or `markdown_path`, not both"));
            }
            (None, None) => {
                return Err(err(
                    "missing the content: pass `markdown` or `markdown_path`",
                ));
            }
            (Some(m), None) => m.to_owned(),
            (None, Some(rel)) => {
                if !has_ext(rel, &["md", "markdown", "txt"]) {
                    return Err(err("`markdown_path` must name a .md file"));
                }
                let bytes = read_input(self.0.as_ref(), ctx, rel, MAX_INPUT_BYTES)?;
                String::from_utf8(bytes).map_err(|_| err("the Markdown file is not valid UTF-8"))?
            }
        };
        if markdown.trim().is_empty() {
            return Err(err("the Markdown is empty"));
        }
        if markdown.len() > MAX_MARKDOWN_BYTES {
            return Err(err(format!(
                "the Markdown is too large ({} bytes, limit {MAX_MARKDOWN_BYTES})",
                markdown.len()
            )));
        }
        let header = opt_str_field(&input, "header").map(str::to_owned);
        if header
            .as_ref()
            .is_some_and(|h| h.chars().count() > MAX_HEADER_CHARS)
        {
            return Err(err(format!(
                "`header` is longer than {MAX_HEADER_CHARS} characters"
            )));
        }
        let spec = Spec {
            markdown,
            title: opt_str_field(&input, "title").map(str::to_owned),
            subtitle: opt_str_field(&input, "subtitle").map(str::to_owned),
            style,
            landscape: input
                .get("landscape")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            header,
        };
        // Building is work (and reads pictures): off the async threads, with its own copies.
        let (ops, ctx2) = (self.0.clone(), ctx.clone());
        let built = tokio::task::spawn_blocking(move || {
            let loader: PictureLoader<'_> =
                Box::new(|rel| read_input(ops.as_ref(), &ctx2, rel, MAX_INPUT_BYTES));
            build(spec, loader)
        })
        .await
        .map_err(|e| err(format!("building the document failed: {e}")))??;
        let expected = (built.headings, built.tables);
        let written = super::read::docx_shape_of_bytes(&built.bytes)
            .map_err(|e| err(format!("the document came out damaged: {e}")))?;
        super::save(
            self.0.as_ref(),
            ctx,
            Output {
                tool: "make_docx",
                noun: "the Word document",
                rel: path,
                overwrite: super::wants_overwrite(&input),
                summary: describe(&built),
                notes: built.notes,
                bytes: built.bytes,
                verify: Box::new(move |full| check_saved(full, expected, &written)),
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};
    use crate::tools::office::read::ReadDoc;

    const DOC: &str = "# Plan\n\nIntro with **bold**, *italic* and `code`.\n\n## Steps\n\n\
        1. First\n2. Second\n   - nested a\n   - nested b\n3. Third\n\n- bullet\n\n\
        | Name | Qty |\n|------|-----|\n| Ann | 3 |\n| Bo | 4 |\n\n> A wise quote\n\n---\n\n### End\n\nDone.\n";

    fn part(bytes: &[u8], name: &str) -> String {
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut text = String::new();
        zip.by_name(name)
            .unwrap_or_else(|_| panic!("no {name}"))
            .read_to_string(&mut text)
            .unwrap();
        text
    }

    fn names(bytes: &[u8]) -> Vec<String> {
        let zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        zip.file_names().flatten().map(|n| n.into_owned()).collect()
    }

    fn spec(md: &str, style: DocStyle) -> Spec {
        Spec {
            markdown: md.into(),
            title: None,
            subtitle: None,
            style,
            landscape: false,
            header: None,
        }
    }

    fn no_pictures() -> PictureLoader<'static> {
        Box::new(|_| Err(err("no pictures here")))
    }

    fn make(md: &str, style: DocStyle) -> Built {
        build(spec(md, style), no_pictures()).unwrap()
    }

    #[test]
    fn markdown_becomes_the_expected_parts() {
        let mut s = spec(DOC, DocStyle::Report);
        s.title = Some("The Title".into());
        let built = build(s, no_pictures()).unwrap();
        assert_eq!((built.headings, built.tables), (3, 1));
        let xml = part(&built.bytes, "word/document.xml");
        assert_eq!(xml.matches("<w:tbl>").count(), 1);
        assert_eq!(
            xml.matches("<w:tr>").count() + xml.matches("<w:tr ").count(),
            3
        );
        for style in ["Title", "Heading1", "Heading2", "Heading3"] {
            assert_eq!(
                xml.matches(&format!("w:val=\"{style}\"")).count(),
                1,
                "{style}"
            );
        }
        assert_eq!(xml.matches("<w:numPr>").count(), 6);
        // The rule is a page break before the next paragraph, not a paragraph holding a break.
        assert_eq!(xml.matches("<w:pageBreakBefore").count(), 1);
        assert_eq!(xml.matches("w:type=\"page\"").count(), 0);
        assert!(xml.contains("w:fill=\"D9E2F3\""), "header shading");
        assert!(xml.contains("Consolas"));
        assert!(xml.contains("<w:pBdr>"), "title divider");
        for side in ["w:left ", "w:right ", "w:top "] {
            assert!(
                !xml[xml.find("<w:pBdr>").unwrap()..]
                    .split("</w:pBdr>")
                    .next()
                    .unwrap()
                    .contains(side),
                "{side}"
            );
        }
        assert!(
            xml.contains("w:w=\"11906\"") && xml.contains("w:h=\"16838\""),
            "A4"
        );
        assert!(xml.contains("w:top=\"1417\""), "2.5 cm margins");
        assert_eq!(describe(&built).split(", ").last(), Some("1 table"));
    }

    #[test]
    fn fonts_are_set_everywhere() {
        let built = make("Plain text and `code`.\n", DocStyle::Report);
        let styles = part(&built.bytes, "word/styles.xml");
        let xml = part(&built.bytes, "word/document.xml");
        let defaults = &styles
            [styles.find("<w:docDefaults>").unwrap()..styles.find("</w:docDefaults>").unwrap()];
        for attr in [
            "w:ascii=\"Arial\"",
            "w:hAnsi=\"Arial\"",
            "w:eastAsia=\"Yu Gothic\"",
            "w:cs=\"Arial\"",
        ] {
            assert!(defaults.contains(attr), "{attr}: {defaults}");
            assert!(xml.contains(attr), "{attr}");
        }
        // Every heading style names its fonts too.
        assert!(styles.matches("w:ascii=\"Arial\"").count() >= 5, "{styles}");
        // Headings: based on Normal, with an outline level.
        assert!(
            styles.contains("w:basedOn w:val=\"Normal\"")
                && styles.contains("w:outlineLvl w:val=\"0\"")
        );
    }

    #[test]
    fn styles_differ_and_the_footer_has_page_numbers() {
        let report = make(DOC, DocStyle::Report);
        let letter = make("Dear Ann,\n\nThanks.\n", DocStyle::Letter);
        assert!(part(&report.bytes, "word/footer1.xml").contains("PAGE"));
        assert!(!part(&letter.bytes, "word/document.xml").contains("w:val=\"Title\""));
        assert!(part(&letter.bytes, "word/document.xml").contains("w:jc w:val=\"right\""));
        let cv = make(
            "# Jane Example\n\njane@example.com | +84 912 345 678\n\n## Skills\n\n- Rust\n",
            DocStyle::Cv,
        );
        let xml = part(&cv.bytes, "word/document.xml");
        let styles = part(&cv.bytes, "word/styles.xml");
        assert!(xml.contains("w:val=\"Heading1\""));
        assert!(styles.contains("w:val=\"52\""), "26 pt name");
        // The contact line is small and grey, and a divider follows it; sections have a line.
        assert!(xml.contains("jane@example.com"));
        assert_eq!(
            xml.matches("<w:pBdr>").count(),
            1,
            "divider after the contact line"
        );
        assert!(styles.contains("<w:pBdr>"), "section heading line");
    }

    #[test]
    fn a_cv_without_contact_info_still_gets_its_divider() {
        let cv = make(
            "# Jane Example\n\nI build things.\n\n## Skills\n",
            DocStyle::Cv,
        );
        let xml = part(&cv.bytes, "word/document.xml");
        assert_eq!(xml.matches("<w:pBdr>").count(), 1);
        let divider = xml.find("<w:pBdr>").unwrap();
        assert!(
            divider < xml.find("I build things").unwrap(),
            "divider comes before the text"
        );
        // Title and subtitle parameters.
        let mut s = spec("## Skills\n\n- Rust\n", DocStyle::Cv);
        s.title = Some("Jane Example".into());
        s.subtitle = Some("Hanoi · jane@example.com".into());
        let xml = part(&build(s, no_pictures()).unwrap().bytes, "word/document.xml");
        assert!(xml.contains("Hanoi") && xml.matches("<w:pBdr>").count() == 1);
        assert!(
            looks_like_contact("a@b.c")
                && looks_like_contact("+84 912 345 678")
                && !looks_like_contact("I build things.")
        );
    }

    #[test]
    fn tables_fill_the_page_by_their_content() {
        let w = column_widths(&[40, 6, 6], 9072);
        assert_eq!(w.iter().sum::<usize>(), 9072);
        assert!(w[0] > 3 * w[1] && w[1].abs_diff(w[2]) <= 1, "{w:?}");
        let tiny = column_widths(&[1; 20], 9072);
        assert_eq!(tiny.iter().sum::<usize>(), 9072);
        assert!(tiny.iter().all(|w| *w >= 400), "{tiny:?}");
        let built = make(
            "| Description of the thing | Qty |\n|---|---|\n| a long long long text | 3 |\n",
            DocStyle::Report,
        );
        let xml = part(&built.bytes, "word/document.xml");
        assert!(xml.contains("<w:tblW w:w=\"5000\" w:type=\"pct\""), "{xml}");
        assert!(xml.contains("<w:tblLayout w:type=\"fixed\""), "{xml}");
        assert!(
            xml.contains("w:tblCellMar") || xml.contains("<w:tblCellMar"),
            "padding"
        );
        let grid: Vec<usize> = xml
            .split("<w:gridCol w:w=\"")
            .skip(1)
            .map(|s| s.split('"').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(grid.len(), 2);
        assert_eq!(grid.iter().sum::<usize>(), 9072);
        assert!(grid[0] > grid[1]);
        // Landscape is wider.
        let mut s = spec("| a | b |\n|---|---|\n| 1 | 2 |\n", DocStyle::Report);
        s.landscape = true;
        let xml = part(&build(s, no_pictures()).unwrap().bytes, "word/document.xml");
        assert!(xml.contains("<w:tblW w:w=\"5000\""), "{xml}");
        assert!(xml.contains("w:w=\"16838\"") && xml.contains("w:orient=\"landscape\""));
    }

    #[test]
    fn links_alignment_and_list_numbers() {
        let built = make(
            "See [the site](https://example.com) or [mail](mailto:a@b.c) or [bad](javascript:alert).\n\n\
             | L | C | R |\n|:--|:-:|--:|\n| 1 | 2 | 3 |\n\n3. three\n4. four\n",
            DocStyle::Report,
        );
        let xml = part(&built.bytes, "word/document.xml");
        assert_eq!(xml.matches("<w:hyperlink").count(), 2, "{xml}");
        let rels = part(&built.bytes, "word/_rels/document.xml.rels");
        assert!(
            rels.contains("https://example.com") && rels.contains("mailto:a@b.c"),
            "{rels}"
        );
        assert!(!rels.contains("javascript"));
        assert!(xml.contains("the site") && xml.contains("bad"));
        assert_eq!(
            xml.matches("w:jc w:val=\"center\"").count(),
            2,
            "header and body cell"
        );
        assert_eq!(xml.matches("w:jc w:val=\"right\"").count(), 2);
        let numbering = part(&built.bytes, "word/numbering.xml");
        assert!(numbering.contains("<w:start w:val=\"3\""), "{numbering}");
        assert!(
            built.notes.iter().any(|n| n.contains("javascript:alert")),
            "{:?}",
            built.notes
        );
    }

    #[test]
    fn lists_in_a_row_have_no_empty_paragraph_between_them() {
        let one = make("- a\n- b\n\n1. c\n2. d\n\nText.\n", DocStyle::Report);
        let xml = part(&one.bytes, "word/document.xml");
        // The empty spacer paragraphs have no run: one after the second list, none between.
        let empty = xml.matches("<w:pPr><w:rPr /></w:pPr></w:p>").count();
        assert_eq!(empty, 1, "{xml}");
    }

    #[test]
    fn raw_html_is_counted_not_hidden() {
        let built = make(
            "one<br>two <u>under</u> <span>x</span>\n\n<div>block</div>\n",
            DocStyle::Report,
        );
        let xml = part(&built.bytes, "word/document.xml");
        assert_eq!(
            xml.matches("<w:br w:type=\"textWrapping\"").count() + xml.matches("<w:br />").count(),
            1,
            "{xml}"
        );
        assert_eq!(xml.matches("<w:u w:val=\"single\"").count(), 1);
        assert!(
            built
                .notes
                .iter()
                .any(|n| n.starts_with("3 raw HTML fragments were ignored")),
            "{:?}",
            built.notes
        );
    }

    #[test]
    fn the_spoken_line_counts_what_is_there() {
        let b = make("# Hi there\n\nOne two three.\n", DocStyle::Report);
        assert_eq!(describe(&b), "5 words, 1 heading");
        let c = make("Just one.\n\n| a |\n|---|\n| b |\n", DocStyle::Report);
        assert_eq!(describe(&c), "4 words, 1 table");
    }

    #[test]
    fn jpeg_pictures_are_stored_as_jpeg() {
        let jpeg: Vec<u8> = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xC0, 0, 11, 8, 0, 20, 0, 30, 3, 0,
        ];
        let mut png = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
        ];
        png.extend_from_slice(&[0, 0, 0, 8, 0, 0, 0, 8, 8, 2, 0, 0, 0]);
        let loader: PictureLoader<'static> = Box::new(move |name| {
            Ok(if name.ends_with("jpg") {
                jpeg.clone()
            } else {
                png.clone()
            })
        });
        let built = build(
            spec("![a](a.jpg)\n\n![b](b.png)\n", DocStyle::Report),
            loader,
        )
        .unwrap();
        assert_eq!(built.pictures, 2);
        let all = names(&built.bytes);
        let media: Vec<&String> = all
            .iter()
            .filter(|n| n.starts_with("word/media/") && !n.ends_with('/'))
            .collect();
        assert_eq!(media.len(), 2, "{all:?}");
        assert_eq!(
            media.iter().filter(|n| n.ends_with(".jpeg")).count(),
            1,
            "{media:?}"
        );
        assert_eq!(
            media.iter().filter(|n| n.ends_with(".png")).count(),
            1,
            "{media:?}"
        );
        let jpeg_name = media.iter().find(|n| n.ends_with(".jpeg")).unwrap();
        let base = jpeg_name.rsplit('/').next().unwrap();
        let rels = part(&built.bytes, "word/_rels/document.xml.rels");
        assert!(rels.contains(&format!("media/{base}")), "{rels}");
        assert!(part(&built.bytes, "[Content_Types].xml").contains("Extension=\"jpeg\""));
        // The part really is the picture.
        let mut z = zip::ZipArchive::new(Cursor::new(&built.bytes[..])).unwrap();
        let mut head = [0u8; 2];
        z.by_name(jpeg_name).unwrap().read_exact(&mut head).unwrap();
        assert_eq!(head, [0xFF, 0xD8]);
        // Without a JPEG the bytes are not touched.
        assert!(
            !fix_jpegs(make("x\n", DocStyle::Report).bytes)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn write_then_read_back() {
        let tmp = TempDir::new("docx");
        let ctx = test_ctx(tmp.path());
        let out = MakeDocx(None)
            .call(
                json!({"path": "r/report.docx", "markdown": DOC, "title": "Q3", "header": "Acme"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            out.lines()
                .next()
                .unwrap()
                .starts_with("Created report.docx: "),
            "{out}"
        );
        assert!(
            out.lines()
                .next()
                .unwrap()
                .ends_with("words, 3 headings, 1 table."),
            "{out}"
        );
        let text = ReadDoc(None)
            .call(json!({"path": "r/report.docx"}), &ctx)
            .await
            .unwrap();
        assert!(text.contains("# Plan"), "{text}");
        assert!(
            text.contains("## Steps") && text.contains("### End"),
            "{text}"
        );
        assert!(
            text.contains("Name\tQty") && text.contains("Ann\t3") && text.contains("Bo\t4"),
            "{text}"
        );
        assert!(text.contains("Intro with bold, italic and code."), "{text}");
        assert!(
            text.contains("Second") && text.contains("nested a") && text.contains("A wise quote"),
            "{text}"
        );
        assert!(
            text.contains("[header] Acme") && text.contains("[footer] Page"),
            "{text}"
        );
    }

    /// Its own check must not cry wolf: every kind of content passes it, in every style.
    #[tokio::test]
    async fn the_documents_own_check_passes_for_every_kind_of_content() {
        let tmp = TempDir::new("docx-check");
        let ctx = test_ctx(tmp.path());
        let rich = format!(
            "{DOC}\n\n```\nlet x = 1;\n```\n\nLine one<br>line two and <u>under</u> and <span>raw</span>.\n\n\
             - [a link](https://example.com)\n\n#### Four\n\n##### Five\n\n| A | B |\n|---|---|\n| 1 | - a<br>b |\n\n\
             Text with é, ß and 日本語 words.\n"
        );
        let mut n = 0;
        for style in ["report", "letter", "cv"] {
            for (markdown, title) in [
                (rich.as_str(), Some("A title")),
                ("one", None),
                ("# Only a heading\n", None),
                ("---\n\ntext\n", Some("T")),
            ] {
                for landscape in [false, true] {
                    n += 1;
                    let mut v = json!({"path": format!("d{n}.docx"), "markdown": markdown,
                        "style": style, "landscape": landscape, "header": "Acme"});
                    if let Some(t) = title {
                        v["title"] = json!(t);
                        v["subtitle"] = json!("sub");
                    }
                    let out = MakeDocx(None).call(v.clone(), &ctx).await.unwrap();
                    assert!(
                        out.contains("\nChecked: opens, ") && !out.contains("Check failed"),
                        "{v}: {out}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn pictures_are_scaled_and_bad_ones_are_noted() {
        let tmp = TempDir::new("docx-pic");
        let ctx = test_ctx(tmp.path());
        let mut png = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
        ];
        png.extend_from_slice(&2000u32.to_be_bytes());
        png.extend_from_slice(&1000u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]);
        std::fs::write(tmp.path().join("wide.png"), &png).unwrap();
        assert_eq!(picture_size(&png), Some((2000, 1000)));
        assert_eq!(fit_picture(2000, 1000, 604), (604, 302));
        assert_eq!(fit_picture(100, 50, 604), (100, 50));
        assert_eq!(fit_picture(500, 4000, 604), (110, 880));
        let out = MakeDocx(None)
            .call(
                json!({"path": "p.docx", "markdown": "Look:\n\n![chart](wide.png)\n\n![x](missing.png)\n\n![r](https://e.com/a.png)\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            out.lines().next().unwrap().ends_with("1 word, 1 picture."),
            "{out}"
        );
        assert!(
            out.contains("picture \"missing.png\" was left out"),
            "{out}"
        );
        assert!(out.contains("only picture files in the workspace"), "{out}");
        let bytes = std::fs::read(tmp.path().join("p.docx")).unwrap();
        let xml = part(&bytes, "word/document.xml");
        assert_eq!(xml.matches("<w:drawing>").count(), 1);
        assert!(xml.contains(&format!("cx=\"{}\"", 604 * 9525)), "{xml}");
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xC0, 0, 11, 8, 0, 20, 0, 30, 3, 0,
        ];
        assert_eq!(picture_size(&jpeg), Some((30, 20)));
        assert_eq!(picture_size(b"GIF89a"), None);
    }

    #[tokio::test]
    async fn rules_for_paths_and_arguments() {
        let tmp = TempDir::new("docx-rules");
        let ctx = test_ctx(tmp.path());
        let call = |v: Value| MakeDocx(None).call(v, &ctx);
        for (v, want) in [
            (json!({"path": "a.txt", "markdown": "x"}), ".docx"),
            (json!({"path": "a.docx"}), "missing the content"),
            (
                json!({"path": "a.docx", "markdown": "x", "markdown_path": "a.md"}),
                "not both",
            ),
            (
                json!({"path": "a.docx", "markdown": "  "}),
                "missing the content",
            ),
            (
                json!({"path": "a.docx", "markdown": "x", "style": "fancy"}),
                "report, letter, cv",
            ),
            (json!({"path": "../a.docx", "markdown": "x"}), ".."),
            (json!({"path": "/tmp/a.docx", "markdown": "x"}), "absolute"),
            (
                json!({"path": "a.docx", "markdown_path": "nope.md"}),
                "no such file",
            ),
        ] {
            let e = call(v.clone()).await.unwrap_err().to_string();
            assert!(e.contains(want), "{v}: {e}");
        }
        let huge = "x ".repeat(MAX_MARKDOWN_BYTES);
        let e = call(json!({"path": "a.docx", "markdown": huge}))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("too large"), "{e}");
        std::fs::write(tmp.path().join("in.md"), "# From file\n").unwrap();
        call(json!({"path": "a.docx", "markdown_path": "in.md"}))
            .await
            .unwrap();
        let e = call(json!({"path": "a.docx", "markdown": "y"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("already exists"), "{e}");
        let out = call(json!({"path": "a.docx", "markdown": "# New\n", "overwrite": true}))
            .await
            .unwrap();
        assert!(out.starts_with("Replaced a.docx"), "{out}");
        // No undo journal behind a tool without home reach: it does not promise an undo.
        assert!(!out.contains("undo_change"), "{out}");
        let text = ReadDoc(None)
            .call(json!({"path": "a.docx"}), &ctx)
            .await
            .unwrap();
        assert!(
            text.contains("# New") && !text.contains("From file"),
            "{text}"
        );
    }

    #[test]
    fn the_tool_is_sensitive_and_its_spec_short() {
        let t = MakeDocx(None);
        assert!(t.sensitive() && t.sensitive_for(&json!({"path": "a.docx"})));
        assert_eq!(
            t.confirm_summary(&json!({"path": "a.docx", "markdown": "x"}))
                .unwrap(),
            "make a Word document at a.docx"
        );
        assert!(t.confirm_summary(&json!({"path": "a.docx"})).is_none());
        let spec = t.spec();
        assert_eq!(spec.name, "make_docx");
        assert!(spec.description.len() < 1100, "{}", spec.description.len());
    }

    /// Writes samples for opening in Word or Quick Look by hand.
    /// Run with `cargo test -p emily-agent tools::office -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "writes sample files for opening by hand"]
    async fn docx_samples_for_word() {
        let dir = std::env::temp_dir().join("emily-office-samples");
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = test_ctx(&dir);
        let call = |v: Value| MakeDocx(None).call(v, &ctx);
        let report = format!(
            "{DOC}\n\n## Links\n\nSee [the site](https://example.com).\n\n| Description | Qty | Price |\n|:--|--:|--:|\n| A rather long description of a thing | 3 | 9.50 |\n| Short | 12 | 100.00 |\n"
        );
        let cv = "# Jane Example\n\njane@example.com | +84 912 345 678 | Hanoi\n\n## Experience\n\n### Engineer, Acme\n\n2020 - now\n\n- Built things in Rust\n- Led a team of 4\n\n## Skills\n\n- Rust, Python, SQL\n";
        for v in [
            json!({"path": "report.docx", "markdown": report, "style": "report", "title": "Quarterly plan", "header": "Acme - internal", "overwrite": true}),
            json!({"path": "letter.docx", "markdown": "Dear Ann,\n\nThank you for your time.\n\nBest regards,\n\nJane\n", "style": "letter", "overwrite": true}),
            json!({"path": "cv.docx", "markdown": cv, "style": "cv", "overwrite": true}),
            json!({"path": "wide.docx", "markdown": report, "landscape": true, "overwrite": true}),
        ] {
            println!("{}", call(v).await.unwrap());
        }
        println!("open {}", dir.display());
    }
}
