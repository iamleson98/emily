//! Office files: `make_xlsx` (Excel), `make_docx` (Word) and `read_doc` (PDF, Word, Excel, CSV).
//!
//! The model gives the content and structure; code gives the look ([`theme`]). The two writers
//! are for the `deep_work` sub-agent only, so ordinary conversation pays no tokens for them.
//! They follow the rules of `make_pdf`: a workspace path is written at once, a path outside it
//! is staged for the user's yes, an existing file is never replaced unless `overwrite` is true.
//! The first line of every result is built by code and can be spoken as it is.

pub mod calc;
pub mod docx;
pub mod read;
pub mod theme;
pub mod xlsx;

use serde_json::Value;

use super::file_ops::{FileOps, Mode};
use super::file_write::{self, Replace};
use super::files::{display_rel, resolve_existing};
use super::pdf::ALREADY_EXISTS;
use super::size::human_size;
use super::{ToolContext, opt_str_field};
use crate::confirm::PendingAction;
use crate::error::AgentError;

/// Largest file `make_xlsx` or `make_docx` writes.
pub const MAX_OUTPUT_BYTES: usize = 20 * 1024 * 1024;
/// Largest input file (CSV, Markdown, picture) the writers read.
pub const MAX_INPUT_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) fn err(msg: impl Into<String>) -> AgentError {
    AgentError::tool(msg.into())
}

/// Whether the file name of `path` ends in one of `exts` (any letter case), with something
/// before the dot.
pub(crate) fn has_ext(path: &str, exts: &[&str]) -> bool {
    let name = path.trim().rsplit(['/', '\\']).next().unwrap_or("");
    let lower = name.to_ascii_lowercase();
    exts.iter()
        .any(|e| lower.len() > e.len() + 1 && lower.ends_with(&format!(".{e}")))
}

/// The last part of a path, for speaking.
pub(crate) fn file_name(path: &str) -> &str {
    path.trim().rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Whether the call asks for a replace.
pub(crate) fn wants_overwrite(input: &Value) -> bool {
    input
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The confirmation text of a writer ("make an Excel file at x.xlsx"); `None` while the content
/// is missing.
pub(crate) fn summary_for(input: &Value, what: &str, has_content: bool) -> Option<String> {
    let path = super::summary_excerpt(opt_str_field(input, "path")?, 60);
    has_content.then(|| format!("make {what} at {path}"))
}

/// A workspace file (or, with home reach, one under `~`) read whole, at most `limit` bytes.
pub(crate) fn read_input(
    ops: Option<&FileOps>,
    ctx: &ToolContext,
    rel: &str,
    limit: u64,
) -> Result<Vec<u8>, AgentError> {
    let full = match ops {
        None => resolve_existing(&ctx.workspace, rel)?,
        Some(ops) => ops.resolve(ctx, rel, Mode::Existing)?.full,
    };
    let meta = std::fs::metadata(&full)?;
    if !meta.is_file() {
        return Err(err(format!("`{rel}` is not a regular file")));
    }
    if meta.len() > limit {
        return Err(err(format!(
            "`{rel}` is too large ({} bytes, limit {limit})",
            meta.len()
        )));
    }
    Ok(std::fs::read(&full)?)
}

/// A finished file waiting to be saved.
pub(crate) struct Output<'a> {
    /// The tool's name (for the confirmation).
    pub tool: &'static str,
    /// What the file is, for the confirmation ("an Excel file").
    pub noun: &'static str,
    /// The path the model gave.
    pub rel: &'a str,
    pub overwrite: bool,
    pub bytes: Vec<u8>,
    /// What the file holds in a few words ("2 sheets, 48 rows, total 12,400").
    pub summary: String,
    /// Things the model should know (cells kept as text), after the first line.
    pub notes: Vec<String>,
}

/// Save `out` under the rules of `make_pdf` and answer with the spoken first line, then where it
/// is.
pub(crate) async fn save(
    ops: Option<&FileOps>,
    ctx: &ToolContext,
    out: Output<'_>,
) -> Result<String, AgentError> {
    if out.bytes.len() > MAX_OUTPUT_BYTES {
        return Err(err(format!(
            "the file came out too large ({}, limit {}); make it smaller",
            human_size(out.bytes.len() as u64),
            human_size(MAX_OUTPUT_BYTES as u64)
        )));
    }
    let file_write::WriteTarget { full, direct } = file_write::write_target(ops, ctx, out.rel)?;
    let existed = match full.symlink_metadata() {
        Ok(m) if !m.is_file() => return Err(err("that path is not a regular file")),
        Ok(_) => true,
        Err(_) => false,
    };
    // Said before anybody is asked; checked again inside the write.
    if existed && !out.overwrite {
        return Err(err(ALREADY_EXISTS));
    }
    let shown = match ops {
        Some(ops) => ops.show(ctx, &full),
        None => display_rel(&ctx.workspace, &full),
    };
    let size = human_size(out.bytes.len() as u64);
    let first = format!(
        "{} {}: {}.",
        if existed { "Replaced" } else { "Created" },
        file_name(out.rel),
        out.summary
    );
    let mut text = format!("{first}\nSaved at {shown} ({size}).");
    if existed {
        text.push_str(" undo_change can put the old file back.");
    }
    for note in &out.notes {
        text.push('\n');
        text.push_str(note);
    }
    let description = if existed {
        format!(
            "Replace {shown} with a new {}; a backup of the original is kept ({size})",
            out.noun
        )
    } else {
        format!("Create {} {shown}", out.noun)
    };
    let replace = if out.overwrite {
        Replace::Allow
    } else {
        Replace::Refuse(ALREADY_EXISTS)
    };
    let (bytes, label) = (out.bytes, shown);
    if direct {
        file_write::write_bytes(ops, &full, bytes, &label, replace, true).await?;
        return Ok(text);
    }
    // Only a tool with home reach can resolve to a path outside the workspace.
    let Some(ops) = ops.cloned() else {
        return Err(err("that path leaves the workspace"));
    };
    let workspace = ctx.workspace.clone();
    let action = PendingAction::new(out.tool, description, move |_cancel| async move {
        file_write::recheck_target(&ops, &workspace, &full)?;
        file_write::write_bytes(Some(&ops), &full, bytes, &label, replace, false).await?;
        Ok(text)
    });
    ctx.stage_or_run(action).await
}

/// A number as people write it: thousands separators, at most two decimals ("12,400",
/// "1,234.5").
pub(crate) fn format_number(value: f64) -> String {
    let rounded = (value * 100.0).round() / 100.0;
    let text = format!("{:.2}", rounded.abs());
    let (int, frac) = text.split_once('.').unwrap_or((&text, ""));
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    let frac = frac.trim_end_matches('0');
    let sign = if rounded < 0.0 { "-" } else { "" };
    if frac.is_empty() {
        format!("{sign}{grouped}")
    } else {
        format!("{sign}{grouped}.{frac}")
    }
}

/// Windows-1252 bytes 0x80-0x9F as characters (the rest match Unicode); `\0` marks the five
/// bytes that mean nothing.
const CP1252_HIGH: [char; 32] = [
    '€', '\0', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\0', 'Ž', '\0', '\0', '‘',
    '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\0', 'ž', 'Ÿ',
];

/// Text from bytes: UTF-8, or else Windows-1252 (what old spreadsheet exports use). The flag
/// says it was UTF-8.
pub(crate) fn decode_text(bytes: &[u8]) -> (String, bool) {
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_owned(), true),
        Err(_) => (
            bytes
                .iter()
                .map(|&b| match b {
                    0x80..=0x9F => match CP1252_HIGH[usize::from(b - 0x80)] {
                        '\0' => '\u{FFFD}',
                        c => c,
                    },
                    b => char::from(b),
                })
                .collect(),
            false,
        ),
    }
}

/// Split CSV text into rows of cells: quotes, doubled quotes, CRLF and a leading byte-order
/// mark are handled; the separator is the comma, semicolon or tab that the first line has most.
#[cfg(test)]
pub(crate) fn parse_csv(text: &str) -> Vec<Vec<String>> {
    parse_csv_as(text, false)
}

/// [`parse_csv`]; with `tabs` the separator is the tab (a `.tsv` file), whatever the first line
/// looks like.
pub(crate) fn parse_csv_as(text: &str, tabs: bool) -> Vec<Vec<String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let first = text.lines().next().unwrap_or("");
    let sep = if tabs {
        '\t'
    } else {
        [',', ';', '\t']
            .into_iter()
            .max_by_key(|s| first.matches(*s).count())
            .filter(|s| first.contains(*s))
            .unwrap_or(',')
    };
    let (mut rows, mut row, mut cell) = (Vec::new(), Vec::new(), String::new());
    let (mut quoted, mut any) = (false, false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' if quoted || cell.is_empty() => {
                quoted = !quoted;
                any = true;
            }
            c if c == sep && !quoted => {
                row.push(std::mem::take(&mut cell));
                any = true;
            }
            '\r' if !quoted => {}
            '\n' if !quoted => {
                if any || !cell.is_empty() {
                    row.push(std::mem::take(&mut cell));
                    rows.push(std::mem::take(&mut row));
                }
                any = false;
            }
            c => {
                cell.push(c);
                any = true;
            }
        }
    }
    if any || !cell.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_numbers() {
        assert!(has_ext("a/b/Budget.XLSX", &["xlsx"]));
        assert!(!has_ext(".xlsx", &["xlsx"]));
        assert!(!has_ext("a.xlsx.exe", &["xlsx"]));
        assert_eq!(file_name("a/b\\c.docx"), "c.docx");
        assert_eq!(format_number(12400.0), "12,400");
        assert_eq!(format_number(1234.5), "1,234.5");
        assert_eq!(format_number(-0.456), "-0.46");
        assert_eq!(format_number(999.999), "1,000");
    }

    #[test]
    fn csv_quotes_and_separators() {
        let rows = parse_csv("\u{feff}a,b\r\n\"x, y\",\"say \"\"hi\"\"\"\n\n3,\n");
        assert_eq!(
            rows,
            vec![vec!["a", "b"], vec!["x, y", "say \"hi\""], vec!["3", ""]]
        );
        assert_eq!(parse_csv("a;b\n1;2")[1], vec!["1", "2"]);
        assert_eq!(parse_csv("a\tb\n1\t2")[1], vec!["1", "2"]);
        assert!(parse_csv("").is_empty());
        assert_eq!(parse_csv("only")[0], vec!["only"]);
        // A .tsv is split on tabs only.
        assert_eq!(parse_csv_as("a,b\tc\n1,2\t3", true)[1], vec!["1,2", "3"]);
    }

    #[test]
    fn text_that_is_not_utf8_is_read_as_windows_1252() {
        assert_eq!(decode_text("Café".as_bytes()), ("Café".to_owned(), true));
        assert_eq!(
            decode_text(b"Caf\xe9 \x80 5\x99"),
            ("Café € 5™".to_owned(), false)
        );
    }
}
