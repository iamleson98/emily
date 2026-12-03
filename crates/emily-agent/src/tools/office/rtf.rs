//! The plain text of an RTF file, for `read_doc` where macOS's `textutil` is not there
//! (Windows, Linux). Pure code, so it is tested on every system.
//!
//! Handled: paragraphs and line breaks (`\par`, `\line`, `\row`), tabs and table cells, `\uN`
//! Unicode characters (negative `N` too) with their `\ucN` fallback characters skipped, `\'hh`
//! bytes in the document's code page (`\ansicpgN`) or the font's character set (`\fcharsetN`,
//! so a Japanese Shift-JIS run reads right), escaped `\\` `\{` `\}`, the common symbol words
//! (`\emdash`, `\bullet`, quotes), `\binN` data. Skipped: every `{\*\...}` destination, the font,
//! colour, style and list tables, document info, pictures, objects, headers and footers,
//! footnotes and field instructions (the field's shown result is kept).

use std::collections::HashMap;

use encoding_rs::Encoding;

/// Text produced for one file; the rest is dropped.
const MAX_TEXT_CHARS: usize = 16 * 1024 * 1024;
/// Groups deeper than this are not tracked (a hostile file cannot grow the stack).
const MAX_DEPTH: usize = 512;

/// Destinations whose text is not part of the document's body.
const SKIPPED: &[&str] = &[
    "fonttbl",
    "colortbl",
    "stylesheet",
    "listtable",
    "listoverridetable",
    "revtbl",
    "rsidtbl",
    "info",
    "pict",
    "objdata",
    "header",
    "headerl",
    "headerr",
    "headerf",
    "footer",
    "footerl",
    "footerr",
    "footerf",
    "footnote",
    "fldinst",
    "themedata",
    "colorschememapping",
    "latentstyles",
    "datastore",
    "xmlnstbl",
    "filetbl",
    "generator",
    "pgdsctbl",
    "mmathPr",
    "nonshppict",
    "shpinst",
    "background",
    "annotation",
    "atnid",
    "atnauthor",
    "bkmkstart",
    "bkmkend",
];

/// What the current group's text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    Body,
    /// The font table: read for the fonts' character sets, never shown.
    Fonts,
    Skip,
}

#[derive(Debug, Clone, Copy)]
struct Group {
    dest: Dest,
    /// Fallback characters after a `\uN` (`\ucN`).
    uc: usize,
    /// Code page of `\'hh` bytes here (from the font's character set, else the document's).
    codepage: u16,
}

/// The text of an RTF document. Unknown words are ignored; damaged input gives what could be
/// read, never an error.
pub(crate) fn rtf_text(bytes: &[u8]) -> String {
    Parser::new(bytes).run()
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    out: String,
    stack: Vec<Group>,
    /// Groups opened past [`MAX_DEPTH`]: counted so the braces still match.
    overflow: usize,
    group: Group,
    /// The document's code page (`\ansicpgN`).
    doc_codepage: u16,
    /// Font number to code page, from the font table.
    font_pages: HashMap<i32, u16>,
    /// The font being described in the font table.
    table_font: Option<i32>,
    /// `\'hh` bytes waiting to be decoded together (a double-byte character is two of them).
    pending: Vec<u8>,
    /// Fallback characters still to skip after a `\uN`.
    skip_chars: usize,
    /// The first half of a surrogate pair written as two `\uN`.
    high: Option<u32>,
}

impl<'a> Parser<'a> {
    fn new(src: &'a [u8]) -> Self {
        let group = Group {
            dest: Dest::Body,
            uc: 1,
            codepage: 1252,
        };
        Self {
            src,
            pos: 0,
            out: String::new(),
            stack: Vec::new(),
            overflow: 0,
            group,
            doc_codepage: 1252,
            font_pages: HashMap::new(),
            table_font: None,
            pending: Vec::new(),
            skip_chars: 0,
            high: None,
        }
    }

    fn run(mut self) -> String {
        while self.pos < self.src.len() && self.out.len() < MAX_TEXT_CHARS {
            let b = self.src[self.pos];
            self.pos += 1;
            match b {
                b'{' => {
                    self.flush();
                    self.skip_chars = 0;
                    if self.stack.len() >= MAX_DEPTH {
                        self.overflow += 1;
                    } else {
                        self.stack.push(self.group);
                    }
                }
                b'}' => {
                    self.flush();
                    self.skip_chars = 0;
                    if self.overflow > 0 {
                        self.overflow -= 1;
                    } else if let Some(g) = self.stack.pop() {
                        self.group = g;
                    }
                }
                b'\\' => self.control(),
                b'\r' | b'\n' => {}
                _ => {
                    if self.skip_chars > 0 {
                        self.skip_chars -= 1;
                    } else {
                        // Raw 8-bit bytes join the waiting ones (two make a double-byte one).
                        if b.is_ascii() {
                            self.flush();
                        }
                        self.byte_char(b);
                    }
                }
            }
        }
        self.flush();
        tidy(&self.out)
    }

    /// After a backslash.
    fn control(&mut self) {
        let Some(&c) = self.src.get(self.pos) else {
            return;
        };
        if c.is_ascii_alphabetic() {
            let start = self.pos;
            while self.src.get(self.pos).is_some_and(u8::is_ascii_alphabetic) {
                self.pos += 1;
            }
            let word = String::from_utf8_lossy(&self.src[start..self.pos]).into_owned();
            let num_start = self.pos;
            if self.src.get(self.pos) == Some(&b'-') {
                self.pos += 1;
            }
            while self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
            let param = std::str::from_utf8(&self.src[num_start..self.pos])
                .ok()
                .and_then(|s| s.parse::<i64>().ok());
            // One space ends a control word and is part of it.
            if self.src.get(self.pos) == Some(&b' ') {
                self.pos += 1;
            }
            self.word(&word, param);
            return;
        }
        self.pos += 1;
        match c {
            b'\'' => {
                let hex = self.src.get(self.pos..self.pos + 2);
                let byte = hex
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                if let Some(byte) = byte {
                    self.pos += 2;
                    if self.skip_chars > 0 {
                        self.skip_chars -= 1;
                    } else if self.group.dest == Dest::Body {
                        self.pending.push(byte);
                    }
                }
            }
            b'*' => {
                // `{\*\word ...}`: a destination a reader may ignore.
                self.group.dest = Dest::Skip;
            }
            b'\\' | b'{' | b'}' => self.literal(c as char),
            b'~' => self.literal('\u{a0}'),
            b'_' => self.literal('-'),
            b'-' => {} // optional hyphen
            b'\r' | b'\n' => self.text("\n"),
            b'\t' => self.text("\t"),
            _ => {}
        }
    }

    /// A control word and its parameter.
    fn word(&mut self, word: &str, param: Option<i64>) {
        if SKIPPED.contains(&word) {
            self.flush();
            self.group.dest = if word == "fonttbl" {
                Dest::Fonts
            } else {
                Dest::Skip
            };
            return;
        }
        if self.group.dest == Dest::Fonts {
            match (word, param) {
                ("f", Some(n)) => self.table_font = i32::try_from(n).ok(),
                ("fcharset", Some(cs)) => {
                    if let (Some(f), Some(page)) = (self.table_font, charset_codepage(cs)) {
                        self.font_pages.insert(f, page);
                    }
                }
                _ => {}
            }
            return;
        }
        match (word, param) {
            ("ansicpg", Some(n)) => {
                if let Ok(page) = u16::try_from(n) {
                    self.doc_codepage = page;
                    self.group.codepage = page;
                }
            }
            ("mac", _) => {
                self.doc_codepage = 10000;
                self.group.codepage = 10000;
            }
            ("pc", _) => {
                self.doc_codepage = 437;
                self.group.codepage = 437;
            }
            ("pca", _) => {
                self.doc_codepage = 850;
                self.group.codepage = 850;
            }
            ("f", Some(n)) => {
                self.flush();
                let page = i32::try_from(n)
                    .ok()
                    .and_then(|f| self.font_pages.get(&f).copied());
                self.group.codepage = page.unwrap_or(self.doc_codepage);
            }
            ("uc", Some(n)) => self.group.uc = usize::try_from(n).unwrap_or(1).min(8),
            ("u", Some(n)) => {
                self.flush();
                // A signed 16-bit value: -4064 is U+F020.
                let code = u32::try_from(if n < 0 { n + 65536 } else { n }).unwrap_or(0xfffd);
                let c = match (self.high.take(), code) {
                    (_, 0xd800..=0xdbff) => {
                        self.high = Some(code);
                        None
                    }
                    (Some(high), 0xdc00..=0xdfff) => {
                        char::from_u32(0x10000 + ((high - 0xd800) << 10) + (code - 0xdc00))
                    }
                    (_, code) => Some(char::from_u32(code).unwrap_or('\u{fffd}')),
                };
                if let Some(c) = c
                    && self.group.dest == Dest::Body
                {
                    self.out.push(c);
                }
                self.skip_chars = self.group.uc;
            }
            ("bin", Some(n)) => {
                self.flush();
                let n = usize::try_from(n).unwrap_or(0);
                self.pos = self.pos.saturating_add(n).min(self.src.len());
            }
            ("par" | "line" | "sect" | "page" | "row" | "softline", _) => self.text("\n"),
            ("tab" | "cell", _) => self.text("\t"),
            ("emdash", _) => self.literal('\u{2014}'),
            ("endash", _) => self.literal('\u{2013}'),
            ("emspace" | "enspace" | "qmspace", _) => self.literal(' '),
            ("bullet", _) => self.literal('\u{2022}'),
            ("lquote", _) => self.literal('\u{2018}'),
            ("rquote", _) => self.literal('\u{2019}'),
            ("ldblquote", _) => self.literal('\u{201c}'),
            ("rdblquote", _) => self.literal('\u{201d}'),
            _ => {}
        }
    }

    /// A character written as an escape (`\{`, `\~`): counts as one fallback character.
    fn literal(&mut self, c: char) {
        if self.skip_chars > 0 {
            self.skip_chars -= 1;
            return;
        }
        self.flush();
        if self.group.dest == Dest::Body {
            self.out.push(c);
        }
    }

    /// Text from a control word (a new line, a tab): never a fallback character.
    fn text(&mut self, s: &str) {
        self.flush();
        self.skip_chars = 0;
        if self.group.dest == Dest::Body {
            self.out.push_str(s);
        }
    }

    /// A plain byte of text.
    fn byte_char(&mut self, b: u8) {
        if self.group.dest != Dest::Body {
            return;
        }
        if b.is_ascii() {
            self.out.push(b as char);
        } else {
            // 8-bit bytes in the text are in the code page too.
            self.pending.push(b);
        }
    }

    /// Decode the waiting `\'hh` bytes in the current code page.
    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.pending);
        if self.group.dest != Dest::Body {
            return;
        }
        let encoding =
            codepage::to_encoding(self.group.codepage).unwrap_or(encoding_rs::WINDOWS_1252);
        let encoding: &'static Encoding = encoding;
        let (text, _, _) = encoding.decode(&bytes);
        self.out.push_str(&text);
    }
}

/// The code page of an RTF font character set (`\fcharsetN`); `None` keeps the document's.
fn charset_codepage(charset: i64) -> Option<u16> {
    Some(match charset {
        0 => return None,
        77 => 10000,
        128 => 932,
        129 => 949,
        130 => 1361,
        134 => 936,
        136 => 950,
        161 => 1253,
        162 => 1254,
        163 => 1258,
        177 => 1255,
        178 => 1256,
        186 => 1257,
        204 => 1251,
        222 => 874,
        238 => 1250,
        255 => 437,
        _ => return None,
    })
}

/// No trailing spaces on a line, at most one empty line in a row, no blank start or end.
fn tidy(text: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_paragraphs_and_formatting_words() {
        let rtf = br"{\rtf1\ansi\deff0{\fonttbl{\f0\fswiss Helvetica;}{\f1 Times;}}
{\colortbl;\red255\green0\blue0;}
{\stylesheet{\s0 Normal;}}
{\info{\title Secret title}{\author Someone}}
\pard\plain Hello \b world\b0 .\par
Second\tab line\line next\par
}";
        assert_eq!(rtf_text(rtf), "Hello world.\nSecond\tline\nnext");
    }

    #[test]
    fn escapes_and_symbols() {
        let rtf = br"{\rtf1\ansi a\\b \{c\} d\~e \emdash\endash \ldblquote q\rdblquote\bullet}";
        assert_eq!(
            rtf_text(rtf),
            "a\\b {c} d\u{a0}e \u{2014}\u{2013}\u{201c}q\u{201d}\u{2022}"
        );
    }

    #[test]
    fn unicode_escapes_skip_their_fallback_characters() {
        // \uc1 (the default): one fallback character, a `?` or a `\'hh`.
        let rtf = br"{\rtf1\ansi caf\u233?s \u-3913\'3f!}";
        assert_eq!(rtf_text(rtf), "caf\u{e9}s \u{f0b7}!");
        // Japanese as Word writes it: \uN with a two-byte fallback (\uc2).
        let rtf = br"{\rtf1\ansi\uc2 \u26085\'93\'fa\u26412\'96\'7b\u35486\'8c\'ea.}";
        assert_eq!(rtf_text(rtf), "\u{65e5}\u{672c}\u{8a9e}.");
        // The skip count belongs to the group.
        let rtf = br"{\rtf1\ansi{\uc0 \u26085}\u26412?}";
        assert_eq!(rtf_text(rtf), "\u{65e5}\u{672c}");
        // A character beyond the first plane: two halves.
        let rtf = br"{\rtf1\ansi smile \u-10179?\u-8704?.}";
        assert_eq!(rtf_text(rtf), "smile \u{1f600}.");
    }

    #[test]
    fn hex_bytes_use_the_code_page_and_the_fonts_character_set() {
        let rtf = br"{\rtf1\ansi\ansicpg1252 Caf\'e9 \'93ok\'94 \'80}";
        assert_eq!(rtf_text(rtf), "Caf\u{e9} \u{201c}ok\u{201d} \u{20ac}");
        // A Shift-JIS font (charset 128): two bytes make one character.
        let rtf = br"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0 Arial;}{\f1\fcharset128 MS Mincho;}}
\f0 A \f1\'93\'fa\'96\'7b\f0  B}";
        assert_eq!(rtf_text(rtf), "A \u{65e5}\u{672c} B");
        // The document's code page.
        let rtf = br"{\rtf1\ansi\ansicpg1251 \'cf\'f0\'e8}";
        assert_eq!(rtf_text(rtf), "\u{41f}\u{440}\u{438}");
    }

    #[test]
    fn destinations_pictures_headers_and_fields() {
        let rtf = br#"{\rtf1\ansi
{\*\generator Riched20;}{\*\expandedcolortbl;;}
{\header Page header\par}{\footer Footer\par}
{\pict\pngblip 89504e470d0a}
{\*\bkmkstart mark}Body{\*\bkmkend mark} text.\par
{\field{\*\fldinst HYPERLINK "https://example.com"}{\fldrslt link text}}\par
{\footnote secret note}after\par
{\object{\*\objdata 0102}{\result shown}}\par
\bin4 {}{}more\par
}"#;
        assert_eq!(rtf_text(rtf), "Body text.\nlink text\nafter\nshown\nmore");
    }

    #[test]
    fn tables_and_damaged_input() {
        let rtf = br"{\rtf1\ansi\trowd\cellx1000\cellx2000 a\cell b\cell\row c\cell d\cell\row}";
        assert_eq!(rtf_text(rtf), "a\tb\nc\td");
        // Unbalanced braces, a cut-off escape, nothing at all: no panic, what could be read.
        assert_eq!(rtf_text(br"{\rtf1 one}}} two\'"), "one two");
        assert_eq!(rtf_text(b""), "");
        assert_eq!(rtf_text(br"{\rtf1 {{{{{{deep"), "deep");
        let deep = format!("{{\\rtf1 {}x{}}}", "{".repeat(2000), "}".repeat(2000));
        assert_eq!(rtf_text(deep.as_bytes()), "x");
    }
}
