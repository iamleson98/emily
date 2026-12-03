//! Office files: `make_xlsx` (Excel), `make_docx` (Word) and `read_doc` (PDF, Word, Excel, CSV).
//!
//! The model gives the content and structure; code gives the look ([`theme`]). The writers
//! are offered to the conversation as the `office` tool pack (see [`crate::packs`]), so a whole
//! document is made in one call, and to the `deep_work` sub-agent. They follow the rules of
//! `make_pdf`: a workspace path is written at once, a path outside it is staged for the user's
//! yes, an existing file is never replaced unless `overwrite` is true.
//! The first line of every result is built by code and can be spoken as it is. After writing,
//! each tool opens the saved file again and says what it found on a `Checked:` line, so nobody
//! needs another round to read it back.

pub mod calc;
pub mod docx;
pub mod read;
// Used by `read_doc` where there is no `textutil`; tested everywhere.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) mod rtf;
pub mod theme;
pub mod xlsx;

use std::path::Path;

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

/// What looking at a saved file again found: what it holds ("opens, 2 pages"), or what is wrong.
pub(crate) type Check = Result<String, String>;

/// Looks at the file that was written (not at the bytes that were meant to be written) and says
/// what it found. Runs on a blocking thread.
pub(crate) type Verifier = Box<dyn FnOnce(&Path) -> Check + Send>;

/// Starts the line of a result that tells the file was opened again and matched what was
/// written. `deep_work` accepts such a result as a read-back.
pub const CHECKED: &str = "Checked: ";
/// Starts the line of a result whose file did not pass its own check.
pub const CHECK_FAILED: &str = "Check failed: ";

/// Whether the result of a document maker carries the tool's own `Checked:` line where the tool
/// puts it: right after the first line of `make_pdf`'s result, or right after the "Saved at"
/// line of the others. The same words further down (in a note, or in text the model wrote into
/// the file) do not count.
pub fn own_check_passed(result: &str) -> bool {
    let mut lines = result.lines().skip(1);
    match lines.next() {
        Some(second) if second.starts_with("Saved at ") => {
            lines.next().is_some_and(|l| l.starts_with(CHECKED))
        }
        Some(second) => second.starts_with(CHECKED),
        None => false,
    }
}

/// Starts the reason of a check that could not be made at all (the PDF reader did not answer):
/// that says nothing against the file.
pub(crate) const UNCHECKED: &str = "could not check: ";

/// The result line for a check: `Checked: opens, 2 pages.`
pub(crate) fn check_line(check: &Check) -> String {
    match check {
        Ok(found) => format!("{CHECKED}{found}."),
        Err(why) if why.starts_with(UNCHECKED) => format!(
            "Could not check the file ({}). It was saved; tell the user it was not checked.",
            why.trim_start_matches(UNCHECKED)
        ),
        Err(why) => format!(
            "{CHECK_FAILED}{why}. The file may be damaged: tell the user, do not say it is fine."
        ),
    }
}

/// Run `verify` on the file at `full` off the async threads.
pub(crate) async fn run_check(full: &Path, verify: Verifier) -> Check {
    let full = full.to_path_buf();
    tokio::task::spawn_blocking(move || verify(&full))
        .await
        .unwrap_or_else(|e| Err(format!("the check did not run: {e}")))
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
    /// Opens the saved file again and compares it with what was written.
    pub verify: Verifier,
}

/// Save `out` under the rules of `make_pdf` and answer with the spoken first line, then where it
/// is, then the result of opening the saved file again.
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
    let head = format!("{first}\nSaved at {shown} ({size}).");
    let notes = out.notes;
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
    let (bytes, label, verify) = (out.bytes, shown, out.verify);
    // The text of the result once the file is there and has been looked at again.
    let finish = move |written: &file_write::Written, check: &Check| {
        // Only when the journal really holds the old file (it keeps none of a huge one).
        let undo = if written.existed && written.journaled {
            " undo_change can put the old file back."
        } else {
            ""
        };
        let mut text = format!("{head}{undo}\n{}", check_line(check));
        for note in &notes {
            text.push('\n');
            text.push_str(note);
        }
        text
    };
    if direct {
        let written = file_write::write_bytes(ops, &full, bytes, &label, replace, true).await?;
        let check = run_check(&full, verify).await;
        return Ok(finish(&written, &check));
    }
    // Only a tool with home reach can resolve to a path outside the workspace.
    let Some(ops) = ops.cloned() else {
        return Err(err("that path leaves the workspace"));
    };
    let workspace = ctx.workspace.clone();
    let action = PendingAction::new(out.tool, description, move |_cancel| async move {
        file_write::recheck_target(&ops, &workspace, &full)?;
        let written =
            file_write::write_bytes(Some(&ops), &full, bytes, &label, replace, false).await?;
        let check = run_check(&full, verify).await;
        Ok(finish(&written, &check))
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

/// The document makers as the conversation has them: with home reach, in the default workspace
/// folder, under the staging rules of every other file change. Temp folders only.
#[cfg(test)]
mod conversation_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::docx::MakeDocx;
    use super::xlsx::MakeXlsx;
    use super::*;
    use crate::confirm::{ConfirmRegistry, Resolution};
    use crate::testutil::{TempDir, test_ctx};
    use crate::tools::Tool;
    use crate::tools::file_ops::FileEnv;

    struct Fx {
        _tmp: TempDir,
        home: PathBuf,
        ws: PathBuf,
        reg: Arc<ConfirmRegistry>,
        ops: FileOps,
    }

    /// A home folder with Emily's workspace folder *not made yet*: the first document makes it.
    fn fx() -> Fx {
        let tmp = TempDir::new("office-conv");
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let data = home.join("Library/Application Support/emily");
        for d in [&data, &home.join("Desktop"), &home.join("Documents")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let ws = home.join("Documents").join("Emily");
        let env = Arc::new(FileEnv::new(
            &home,
            std::slice::from_ref(&data),
            root.join("backups"),
        ));
        Fx {
            _tmp: tmp,
            home,
            ws,
            reg: Arc::new(ConfirmRegistry::new()),
            ops: FileOps::new(env),
        }
    }

    fn ctx(f: &Fx, turn: u64) -> ToolContext {
        let mut c = test_ctx(&f.ws);
        c.user_turn = turn;
        c.confirm = Some(Arc::clone(&f.reg));
        c
    }

    const CV: &str = "jane@example.com | Hanoi\n\n## Experience\n\n### Engineer, Acme\n\n- Built things in Rust\n- Led a team of 4\n\n## Skills\n\n| Skill | Level |\n|---|---|\n| Rust | Expert |\n";

    fn cv(path: &str) -> serde_json::Value {
        json!({"path": path, "markdown": CV, "style": "cv", "title": "Jane Example"})
    }

    fn budget(path: &str) -> serde_json::Value {
        json!({"path": path, "sheets": [{
            "name": "Budget",
            "columns": [{"header": "Item"}, {"header": "Cost", "type": "money"}],
            "rows": [["Rent", 1200], ["Food", 400]],
            "totals": true
        }]})
    }

    #[tokio::test]
    async fn a_new_document_in_the_default_folder_needs_no_yes_and_checks_itself() {
        let f = fx();
        assert!(!f.ws.exists());
        let docx = MakeDocx(Some(f.ops.clone()))
            .call(cv("cv.docx"), &ctx(&f, 1))
            .await
            .unwrap();
        let lines: Vec<&str> = docx.lines().collect();
        assert!(lines[0].starts_with("Created cv.docx: "), "{docx}");
        assert!(lines[1].starts_with("Saved at cv.docx ("), "{docx}");
        assert!(lines[2].starts_with(CHECKED), "{docx}");
        assert!(
            lines[2].contains("opens, ") && lines[2].contains("1 table"),
            "{docx}"
        );
        // Made at once, in the folder that did not exist, and nobody was asked.
        assert!(f.ws.join("cv.docx").is_file());
        assert!(f.reg.question().is_none());

        let xlsx = MakeXlsx(Some(f.ops.clone()))
            .call(budget("budget.xlsx"), &ctx(&f, 1))
            .await
            .unwrap();
        let lines: Vec<&str> = xlsx.lines().collect();
        assert!(
            lines[0].starts_with("Created budget.xlsx: 1 sheet, 2 rows"),
            "{xlsx}"
        );
        // What was read back: the header is not counted, the totals row is.
        assert_eq!(lines[2], "Checked: opens, 1 sheet, 3 rows.", "{xlsx}");
        assert!(f.ws.join("budget.xlsx").is_file());
        assert!(f.reg.question().is_none());
    }

    #[tokio::test]
    async fn an_existing_file_is_kept_unless_overwrite_and_a_replace_can_be_undone() {
        let f = fx();
        let make = |v: serde_json::Value, turn: u64| {
            let (tool, c) = (MakeDocx(Some(f.ops.clone())), ctx(&f, turn));
            async move { tool.call(v, &c).await }
        };
        make(cv("cv.docx"), 1).await.unwrap();
        let before = std::fs::read(f.ws.join("cv.docx")).unwrap();
        let e = make(cv("cv.docx"), 2).await.unwrap_err().to_string();
        assert!(e.contains("already exists"), "{e}");
        assert_eq!(std::fs::read(f.ws.join("cv.docx")).unwrap(), before);
        let mut again = cv("cv.docx");
        again["markdown"] = json!("# New\n\nOther words here.\n");
        again["overwrite"] = json!(true);
        let out = make(again, 3).await.unwrap();
        assert!(out.starts_with("Replaced cv.docx: "), "{out}");
        assert!(
            out.contains("undo_change can put the old file back"),
            "{out}"
        );
        assert!(out.contains("\nChecked: opens, "), "{out}");
        assert_ne!(std::fs::read(f.ws.join("cv.docx")).unwrap(), before);
    }

    #[tokio::test]
    async fn outside_the_default_folder_the_document_is_staged_for_a_yes() {
        let f = fx();
        let out = MakeDocx(Some(f.ops.clone()))
            .call(cv("~/Desktop/cv.docx"), &ctx(&f, 1))
            .await
            .unwrap();
        assert!(
            out.starts_with("Staged for the user's confirmation:"),
            "{out}"
        );
        let target = f.home.join("Desktop/cv.docx");
        assert!(!target.exists(), "nothing is written before the yes");
        assert!(f.reg.question().unwrap().contains("~/Desktop/cv.docx"));
        f.reg.hear_question();
        match f
            .reg
            .resolve(2, "yes", None, 0.9, &CancellationToken::new())
            .await
        {
            Resolution::Ran(t) => {
                assert!(t.contains("Created cv.docx"), "{t}");
                assert!(t.contains("Checked: opens, "), "{t}");
            }
            other => panic!("{other:?}"),
        }
        assert!(target.is_file());
        // The same for a spreadsheet, and for an existing file with overwrite: both still ask.
        let out = MakeXlsx(Some(f.ops.clone()))
            .call(budget("~/Desktop/b.xlsx"), &ctx(&f, 3))
            .await
            .unwrap();
        assert!(out.starts_with("Staged"), "{out}");
        assert!(!f.home.join("Desktop/b.xlsx").exists());
        let mut over = cv("~/Desktop/cv.docx");
        over["overwrite"] = json!(true);
        let out = MakeDocx(Some(f.ops.clone()))
            .call(over, &ctx(&f, 3))
            .await
            .unwrap();
        assert!(out.starts_with("Staged"), "{out}");
        // Without overwrite an existing file is refused before anybody is asked.
        let e = MakeDocx(Some(f.ops.clone()))
            .call(cv("~/Desktop/cv.docx"), &ctx(&f, 4))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("already exists"), "{e}");
        // Off limits stays off limits, and so does leaving the folder with `..`. (The system's
        // own folder in the home folder is `~/Library` on macOS, `~/AppData` on Windows.)
        let system_folder = if cfg!(windows) {
            "~/AppData/x.docx"
        } else {
            "~/Library/x.docx"
        };
        for bad in [system_folder, "~/.ssh/x.docx", "../x.docx", "/tmp/x.docx"] {
            assert!(
                MakeDocx(Some(f.ops.clone()))
                    .call(cv(bad), &ctx(&f, 5))
                    .await
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn a_file_that_fails_its_own_check_says_so() {
        let f = fx();
        let c = ctx(&f, 1);
        let bad = |why: &'static str| -> Verifier { Box::new(move |_| Err(why.to_owned())) };
        let out = |verify| Output {
            tool: "make_docx",
            noun: "the Word document",
            rel: "x.docx",
            overwrite: false,
            bytes: b"not really a document".to_vec(),
            summary: "1 word".into(),
            notes: vec!["A note.".into()],
            verify,
        };
        let text = save(Some(&f.ops), &c, out(bad("it does not open: damaged")))
            .await
            .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Created x.docx: 1 word.");
        assert!(lines[2].starts_with(CHECK_FAILED), "{text}");
        assert!(lines[2].contains("it does not open: damaged"), "{text}");
        assert_eq!(lines[3], "A note.");
        assert!(!text.contains("\nChecked: "), "{text}");
        assert!(!own_check_passed(&text));
        // A check that could not be made says so, and is not a pass either.
        let unchecked = check_line(&Err(format!("{UNCHECKED}the PDF reader did not answer")));
        assert!(unchecked.starts_with("Could not check the file (the PDF reader did not answer)"));
        assert!(!unchecked.contains("damaged") && !own_check_passed(&format!("a\nb\n{unchecked}")));
        // Where the line must stand to count.
        let line = check_line(&Ok("opens, 2 pages".into()));
        assert!(own_check_passed(&format!("Made a.pdf (1 KB)\n{line}")));
        assert!(own_check_passed(&format!(
            "Created a.docx: 1 word.\nSaved at a.docx (1 KB).\n{line}"
        )));
        assert!(!own_check_passed(&format!(
            "Created a.docx: 1 word.\nSaved at a.docx (1 KB).\nA note.\n{line}"
        )));
        assert!(!own_check_passed(&format!(
            "Made a.pdf (1 KB)\nnote\n{line}"
        )));
        assert!(!own_check_passed("Created a.docx"));
        // Real checks: a garbage file is not a Word file, not a workbook.
        let bytes = b"PK nothing".to_vec();
        std::fs::write(f.ws.join("g.docx"), &bytes).unwrap();
        std::fs::write(f.ws.join("g.xlsx"), &bytes).unwrap();
        let none = super::read::DocxShape {
            paragraphs: 0,
            headings: 0,
            tables: 0,
            words: 0,
        };
        assert!(super::docx::check_saved(&f.ws.join("g.docx"), (0, 0), &none).is_err());
        assert!(super::xlsx::check_saved(&f.ws.join("g.xlsx"), &Vec::new()).is_err());
    }

    /// The check compares with what was written: other counts, other sheets or fewer rows fail.
    #[tokio::test]
    async fn the_check_compares_the_file_with_what_was_written() {
        let f = fx();
        MakeDocx(Some(f.ops.clone()))
            .call(cv("cv.docx"), &ctx(&f, 1))
            .await
            .unwrap();
        MakeXlsx(Some(f.ops.clone()))
            .call(budget("b.xlsx"), &ctx(&f, 1))
            .await
            .unwrap();
        let docx = f.ws.join("cv.docx");
        // 3 headings (name, Experience, Engineer, Skills = 4 in all) and 1 table were written.
        let found = super::read::docx_shape(&docx).unwrap();
        assert_eq!((found.headings, found.tables), (4, 1), "{found:?}");
        let ok = super::docx::check_saved(&docx, (found.headings, 1), &found);
        assert!(ok.is_ok(), "{ok:?}");
        let words = |n: isize| super::read::DocxShape {
            words: found.words.saturating_add_signed(n),
            ..found
        };
        for (wrong, written) in [
            ((3, 1), found),
            ((4, 0), found),
            ((4, 2), found),
            // One word more or fewer than was written is a mismatch too.
            ((4, 1), words(1)),
            ((4, 1), words(-1)),
        ] {
            let e = super::docx::check_saved(&docx, wrong, &written).unwrap_err();
            assert!(e.contains("it opens, but holds"), "{wrong:?}: {e}");
        }
        let xlsx = f.ws.join("b.xlsx");
        let sheets = vec![("Budget".to_owned(), 3)];
        assert_eq!(
            super::xlsx::check_saved(&xlsx, &sheets).unwrap(),
            "opens, 1 sheet, 3 rows"
        );
        // Another name, another number of sheets, or more rows than there are.
        for wrong in [
            vec![("Other".to_owned(), 3)],
            vec![("Budget".to_owned(), 3), ("More".to_owned(), 1)],
            vec![("Budget".to_owned(), 30)],
        ] {
            let e = super::xlsx::check_saved(&xlsx, &wrong).unwrap_err();
            assert!(e.contains("it opens, but"), "{wrong:?}: {e}");
        }
    }
}
