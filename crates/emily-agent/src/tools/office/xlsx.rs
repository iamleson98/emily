//! `make_xlsx`: an Excel workbook from typed columns and rows. The model gives data; this file
//! gives the look: a table style with a bold coloured header and banded rows, a frozen top row,
//! filters, widths that fit the content, a number format per column, an optional totals row and
//! optional charts to the right of the table.
//!
//! A cell that starts with `=` is a formula when it looks like a sound one (see
//! [`formula_ok`]); cells of a CSV file are never formulas. The totals row is written as a
//! formula *and* with its computed value stored, so a viewer that does not calculate (Quick
//! Look, a read-back) still shows the numbers. A formula's value is stored too when [`calc`]
//! can work it out for sure; otherwise nothing is stored (never a guess). Excel recalculates
//! everything when it opens the file.

use std::cell::Cell as StdCell;
use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use chrono::{Datelike, NaiveDate};
use emily_llm::ToolSpec;
use rust_xlsxwriter::{
    Chart, ChartLegendPosition, ChartType, Color, ExcelDateTime, Format, FormatAlign, Formula,
    Table, TableColumn, TableFunction, TableStyle, Workbook, Worksheet,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::calc::{self, Pos};
use super::theme::ACCENT;
use super::{Check, Output, err, has_ext, read_input};
use crate::error::AgentError;
use crate::tools::file_ops::FileOps;
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext};

/// Most sheets in one workbook.
pub const MAX_SHEETS: usize = 20;
/// Most cells in one workbook (header and totals rows included).
pub const MAX_CELLS: usize = 200_000;
/// Most columns in one sheet.
const MAX_COLUMNS: usize = 100;
/// Longest sheet name Excel accepts.
const MAX_SHEET_NAME: usize = 31;
/// Longest column header (a table's limit) and longest cell text (a cell's limit).
const MAX_HEADER_CHARS: usize = 255;
const MAX_CELL_CHARS: usize = 32_767;
/// Column widths, in characters: never narrower, never wider.
const MIN_WIDTH: f64 = 8.0;
const MAX_WIDTH: f64 = 50.0;
/// Rows looked at to estimate a column's width.
const WIDTH_SAMPLE_ROWS: usize = 1000;
/// Characters of room around a cell's text, and bold text's extra width.
const CELL_PADDING: f64 = 3.0;
const BOLD_FACTOR: f64 = 1.15;
/// Width given to a formula whose value is not known.
const UNKNOWN_FORMULA_CHARS: usize = 12;
/// A portrait page holds about this many characters of column width.
const PORTRAIT_CHARS: f64 = 90.0;
/// Width of a chart in characters of column width (480 px).
const CHART_CHARS: f64 = 70.0;
/// Extra width for the filter button in the header.
const FILTER_PADDING: f64 = 3.0;
const DATE_FORMAT: &str = "yyyy-mm-dd";
const DATE_TIME_FORMAT: &str = "yyyy-mm-dd hh:mm";
const DATE_SECONDS_FORMAT: &str = "yyyy-mm-dd hh:mm:ss";
/// First year a date may have (Excel's calendar starts in 1900).
const MIN_YEAR: i32 = 1900;
/// Rounds of formula evaluation (a formula may use a cell that comes later).
const EVAL_PASSES: usize = 4;
/// Currencies that are written without decimals.
const WHOLE_CURRENCIES: &[&str] = &["₫", "¥", "₩", "VND", "JPY", "KRW", "đ"];
/// Currencies written after the number (`10,000 ₫`); the others come before it.
const SUFFIX_CURRENCIES: &[&str] = &["₫", "đ"];
/// Symbols the CSV type guess knows.
const CURRENCY_SYMBOLS: &[char] = &['$', '€', '£', '¥', '₫', '₩'];
/// Rows of a chart's height, and of the gap, when charts are stacked.
const CHART_ROWS: u32 = 16;
/// Digits a number may have before it is kept as text (a double holds about 15).
const MAX_NUMBER_DIGITS: usize = 15;

/// What a column holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    #[default]
    Text,
    Number,
    Money,
    Percent,
    Date,
}

impl Kind {
    fn numeric(self) -> bool {
        matches!(self, Kind::Number | Kind::Money | Kind::Percent)
    }
}

/// What the totals row says under a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Total {
    None,
    Sum,
    Average,
}

#[derive(Deserialize)]
struct Input {
    path: String,
    sheets: Vec<SheetIn>,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Deserialize)]
struct SheetIn {
    name: String,
    /// Optional with `rows_path`: the first CSV row is then the header and types are guessed.
    columns: Option<Vec<ColumnIn>>,
    rows: Option<Vec<Vec<Value>>>,
    rows_path: Option<String>,
    #[serde(default)]
    totals: bool,
    chart: Option<ChartIn>,
    #[serde(default)]
    charts: Vec<ChartIn>,
}

#[derive(Deserialize, Clone)]
struct ColumnIn {
    header: String,
    #[serde(rename = "type")]
    kind: Option<Kind>,
    currency: Option<String>,
    decimals: Option<u8>,
    width: Option<f64>,
    total: Option<String>,
}

#[derive(Deserialize, Clone)]
struct ChartIn {
    #[serde(rename = "type")]
    kind: String,
    x: String,
    y: Vec<String>,
    title: Option<String>,
}

/// A column, checked.
#[derive(Debug, Clone)]
struct Col {
    header: String,
    kind: Kind,
    currency: Option<String>,
    decimals: Option<u8>,
    width: Option<f64>,
    total: Total,
}

fn decimals_pattern(d: usize) -> String {
    if d == 0 {
        "#,##0".into()
    } else {
        format!("#,##0.{}", "0".repeat(d))
    }
}

impl Col {
    /// The cell format of the column.
    fn format(&self) -> Format {
        // Numbers sit against the right edge and dates against the left one: an indent keeps the
        // two from touching when they are neighbours.
        match self.kind {
            Kind::Text => self.base_format(),
            Kind::Date => self.base_format().set_indent(1),
            _ => self
                .base_format()
                .set_align(FormatAlign::Right)
                .set_indent(1),
        }
    }

    fn base_format(&self) -> Format {
        match self.kind {
            Kind::Text => Format::new(),
            Kind::Number => match self.decimals {
                Some(d) => Format::new().set_num_format(decimals_pattern(d.into())),
                None => Format::new(),
            },
            Kind::Money => {
                let sym = self.currency.as_deref().unwrap_or("");
                let d = self.decimals.map_or_else(
                    || usize::from(!WHOLE_CURRENCIES.contains(&sym)) * 2,
                    usize::from,
                );
                let base = decimals_pattern(d);
                Format::new().set_num_format(if sym.is_empty() {
                    base
                } else if SUFFIX_CURRENCIES.contains(&sym) {
                    format!("{base} \"{sym}\"")
                } else {
                    format!("\"{sym}\"{base}")
                })
            }
            Kind::Percent => {
                let d = usize::from(self.decimals.unwrap_or(1));
                Format::new().set_num_format(if d == 0 {
                    "0%".to_owned()
                } else {
                    format!("0.{}%", "0".repeat(d))
                })
            }
            Kind::Date => Format::new()
                .set_num_format(DATE_FORMAT)
                .set_align(FormatAlign::Left),
        }
    }

    /// The format of a date cell that has a time.
    fn date_time_format(seconds: bool) -> Format {
        Format::new()
            .set_num_format(if seconds {
                DATE_SECONDS_FORMAT
            } else {
                DATE_TIME_FORMAT
            })
            .set_align(FormatAlign::Left)
            .set_indent(1)
    }
}

/// One cell, checked.
#[derive(Debug, Clone, PartialEq)]
enum Cell {
    Empty,
    Text(String),
    Number(f64),
    /// Year, month, day and, when given, hour and minute.
    Date(u16, u8, u8, Option<(u8, u8, u8)>),
    /// A formula, without the leading `=`.
    Formula(String),
}

/// What became of a value.
#[derive(Debug, PartialEq)]
enum Fit {
    Fine,
    /// Did not fit the column type: kept as text.
    Bad,
    /// Starts with `=` but is not a sound formula: kept as text.
    NotAFormula,
}

/// `value` as a cell of a column of `kind`. `formulas` is false for CSV data.
fn to_cell(kind: Kind, value: &Value, formulas: bool) -> (Cell, Fit) {
    let bad = |s: String| (Cell::Text(s), Fit::Bad);
    match value {
        Value::Null => (Cell::Empty, Fit::Fine),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return (Cell::Empty, Fit::Fine);
            }
            if let Some(f) = t.strip_prefix('=') {
                if !formulas {
                    return (Cell::Text(s.clone()), Fit::Fine);
                }
                return if formula_ok(f.trim()) {
                    (Cell::Formula(f.trim().to_owned()), Fit::Fine)
                } else {
                    (Cell::Text(s.clone()), Fit::NotAFormula)
                };
            }
            match kind {
                Kind::Text => (Cell::Text(s.clone()), Fit::Fine),
                Kind::Number | Kind::Money => {
                    parse_number(t).map_or(bad(s.clone()), |n| (Cell::Number(n), Fit::Fine))
                }
                Kind::Percent => {
                    parse_percent(t).map_or(bad(s.clone()), |n| (Cell::Number(n), Fit::Fine))
                }
                Kind::Date => parse_date(t).map_or(bad(s.clone()), |(y, m, d, t)| {
                    (Cell::Date(y, m, d, t), Fit::Fine)
                }),
            }
        }
        Value::Number(n) => match (kind, n.as_f64()) {
            (Kind::Text, _) => (Cell::Text(n.to_string()), Fit::Fine),
            (Kind::Date, _) => bad(n.to_string()),
            (_, Some(f)) if f.is_finite() => (Cell::Number(f), Fit::Fine),
            _ => bad(n.to_string()),
        },
        Value::Bool(b) => (
            Cell::Text(b.to_string()),
            if kind == Kind::Text {
                Fit::Fine
            } else {
                Fit::Bad
            },
        ),
        other => bad(other.to_string()),
    }
}

/// Whether `f` (a formula without its `=`) is safe and well formed enough to be stored: brackets
/// and quotes balanced, no external links or commands, no prose. A formula Excel cannot read
/// would make it offer to "repair" the whole file.
fn formula_ok(f: &str) -> bool {
    if f.is_empty() || f.starts_with('=') || f.len() > 8000 {
        return false;
    }
    let upper = f.to_ascii_uppercase();
    const BANNED: &[&str] = &[
        "WEBSERVICE",
        "RTD(",
        "IMPORT",
        "CALL(",
        "REGISTER",
        "EXEC(",
        "FILTERXML",
        "|",
        "\\\\",
        ":\\",
        "FILE:",
        ".XLS",
        ".XLSX",
        "'[",
    ];
    if BANNED.iter().any(|b| upper.contains(b)) {
        return false;
    }
    // HYPERLINK only to a web address.
    for (at, _) in upper.match_indices("HYPERLINK(") {
        let arg = upper[at + "HYPERLINK(".len()..].trim_start();
        if !(arg.starts_with("\"HTTP://") || arg.starts_with("\"HTTPS://")) {
            return false;
        }
    }
    if f.trim_end()
        .ends_with(['+', '-', '*', '/', '^', '&', '=', '<', '>', ',', ':', '('])
    {
        return false;
    }
    let (mut quoted, mut sheet_quoted, mut round, mut square) = (false, false, 0i32, 0i32);
    let (mut prev, mut spaced) = (' ', false);
    let mut any_word = false;
    for c in f.chars() {
        if c == '"' {
            quoted = !quoted;
            prev = c;
            spaced = false;
            continue;
        }
        if quoted {
            continue;
        }
        // A quoted sheet name ('Monthly Budget'!B5) may hold anything.
        if c == '\'' {
            sheet_quoted = !sheet_quoted;
            prev = c;
            spaced = false;
            continue;
        }
        if sheet_quoted {
            continue;
        }
        match c {
            '(' => round += 1,
            ')' => round -= 1,
            '[' => square += 1,
            ']' => square -= 1,
            _ => {}
        }
        if round < 0 || square < 0 {
            return false;
        }
        if c.is_whitespace() {
            spaced = prev != ' ';
            continue;
        }
        let word = c.is_alphanumeric() || c == '_';
        // Two words side by side ("approx 5 items") are prose, not a formula.
        // (Inside [brackets] a column name may have spaces.)
        if word && spaced && square == 0 && (prev.is_alphanumeric() || prev == '_') {
            return false;
        }
        any_word |= word;
        prev = c;
        spaced = false;
    }
    !quoted && !sheet_quoted && round == 0 && square == 0 && any_word
}

/// "1,234.50", "$12", "(5)", "12 €" as numbers. Text that only looks like a number (ids with a
/// leading zero, very long digit strings) is not one.
fn parse_number(t: &str) -> Option<f64> {
    let mut s: String = t
        .chars()
        .filter(|c| !c.is_whitespace() && !CURRENCY_SYMBOLS.contains(c))
        .collect();
    let negative = s.starts_with('(') && s.ends_with(')');
    if negative {
        s = s[1..s.len() - 1].to_owned();
    }
    // Commas are thousands separators only in the usual 1,234,567.89 shape.
    if s.contains(',') {
        let int = s.split('.').next().unwrap_or("");
        let groups: Vec<&str> = int.trim_start_matches('-').split(',').collect();
        let ok = groups.len() > 1
            && (1..=3).contains(&groups[0].len())
            && groups[1..].iter().all(|g| g.len() == 3);
        if !ok {
            return None;
        }
        s.retain(|c| c != ',');
    }
    let digits = s.chars().filter(char::is_ascii_digit).count();
    if digits == 0 || digits > MAX_NUMBER_DIGITS || s.chars().any(char::is_alphabetic) {
        return None;
    }
    // "007" and "00123" are identifiers, not numbers.
    let bare = s.trim_start_matches(['-', '+']);
    if bare.len() > 1 && bare.starts_with('0') && !bare.starts_with("0.") {
        return None;
    }
    let n: f64 = s.parse().ok()?;
    n.is_finite().then_some(if negative { -n } else { n })
}

/// "12%" as 0.12; a plain "0.12" stays 0.12.
fn parse_percent(t: &str) -> Option<f64> {
    match t.strip_suffix('%') {
        Some(p) => parse_number(p.trim()).map(|n| n / 100.0),
        None => parse_number(t),
    }
}

type Date = (u16, u8, u8, Option<(u8, u8, u8)>);

/// `yyyy-mm-dd` (or with `/`), optionally followed by a time (`10:30`), which is kept.
fn parse_date(t: &str) -> Option<Date> {
    let head = t.get(..10)?;
    let time = match t.get(10..).filter(|r| !r.is_empty()) {
        None => None,
        Some(rest) => {
            let rest = rest.strip_prefix(['T', ' '])?;
            // Hours, minutes and optional seconds, nothing else: a time zone or fractions of a
            // second would have to be dropped, so such a value stays text.
            let mut p = rest.split(':');
            let h = p.next()?.parse::<u8>().ok()?;
            let m = p.next()?.parse::<u8>().ok()?;
            let sec = match p.next() {
                Some(x) => x.parse::<u8>().ok()?,
                None => 0,
            };
            if p.next().is_some() || h >= 24 || m >= 60 || sec >= 60 {
                return None;
            }
            Some((h, m, sec))
        }
    };
    let mut parts = head.split(['-', '/']);
    let (y, m, d) = (
        parts.next()?.parse::<i32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
    );
    if parts.next().is_some() || y < MIN_YEAR || head.as_bytes()[4] != head.as_bytes()[7] {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(y, m, d)?;
    Some((u16::try_from(date.year()).ok()?, m as u8, d as u8, time))
}

// ---------------------------------------------------------------------------------------------
// Guessing the types of a CSV file
// ---------------------------------------------------------------------------------------------

/// How the dates of a CSV column are written.
#[derive(Clone, Copy, PartialEq)]
enum DateOrder {
    Iso,
    DayFirst,
    MonthFirst,
}

/// `a/b/yyyy` or `a.b.yyyy` as (a, b, year).
fn slashed(t: &str) -> Option<(u32, u32, i32)> {
    let mut p = t.trim().split(['/', '.', '-']);
    let (a, b, y) = (p.next()?, p.next()?, p.next()?);
    if p.next().is_some() || y.len() != 4 || a.len() > 2 || b.len() > 2 {
        return None;
    }
    Some((a.parse().ok()?, b.parse().ok()?, y.parse().ok()?))
}

/// The date order of a column, when it is certain.
fn date_order(cells: &[&str]) -> Option<DateOrder> {
    if cells
        .iter()
        .all(|c| parse_date(c).is_some() && c.as_bytes()[4] == b'-')
    {
        return Some(DateOrder::Iso);
    }
    let parsed: Vec<(u32, u32, i32)> = cells.iter().map(|c| slashed(c)).collect::<Option<_>>()?;
    let (day_first, month_first) = (
        parsed.iter().any(|&(a, _, _)| a > 12),
        parsed.iter().any(|&(_, b, _)| b > 12),
    );
    match (day_first, month_first) {
        (true, false) => Some(DateOrder::DayFirst),
        (false, true) => Some(DateOrder::MonthFirst),
        _ => None, // 03/04/2026 could be either: keep the text
    }
}

/// An ISO `yyyy-mm-dd` for a date written in `order`, when it is a real date.
fn to_iso(t: &str, order: DateOrder) -> Option<String> {
    if order == DateOrder::Iso {
        return Some(t.to_owned());
    }
    let (a, b, y) = slashed(t)?;
    let (d, m) = if order == DateOrder::DayFirst {
        (a, b)
    } else {
        (b, a)
    };
    NaiveDate::from_ymd_opt(y, m, d).map(|x| x.format("%Y-%m-%d").to_string())
}

/// The currency symbol every non-empty cell has (before or after the number).
fn common_symbol(cells: &[&str]) -> Option<char> {
    let sym = |c: &str| {
        let t = c.trim();
        t.chars()
            .next()
            .filter(|ch| CURRENCY_SYMBOLS.contains(ch))
            .or_else(|| t.chars().last().filter(|ch| CURRENCY_SYMBOLS.contains(ch)))
    };
    let first = sym(cells.first()?)?;
    cells.iter().all(|c| sym(c) == Some(first)).then_some(first)
}

/// The type of a CSV column from its cells; dates come back as ISO text.
/// A number written with a dot as the thousands separator (`1.200`, `-12.345`): in Vietnamese
/// and many European files that is 1,200, in others 1.2.
fn thousands_dot(t: &str) -> bool {
    let t: String = t
        .chars()
        .filter(|c| !c.is_whitespace() && !CURRENCY_SYMBOLS.contains(c))
        .collect();
    let t = t.strip_prefix('-').unwrap_or(&t);
    let Some((int, frac)) = t.split_once('.') else {
        return false;
    };
    (1..=3).contains(&int.len())
        && !int.starts_with('0')
        && int.chars().all(|c| c.is_ascii_digit())
        && frac.len() == 3
        && frac.chars().all(|c| c.is_ascii_digit())
}

/// Why a CSV column was left as text although it looks like numbers.
const AMBIGUOUS_DOT: &str = "values like 1.200 could be 1,200 or 1.2";
const DECIMAL_COMMA: &str = "its numbers use a decimal comma";

/// The type of a CSV column from its cells, a note when the column was left as text because the
/// numbers could be read two ways, and the cells (dates come back as ISO text). `semicolon` says
/// the file separates cells with `;`, so a comma in a number is a decimal comma.
fn sniff(
    cells: &[String],
    semicolon: bool,
) -> (Kind, Option<String>, Vec<String>, Option<&'static str>) {
    let filled: Vec<&str> = cells
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty() && !c.starts_with('='))
        .collect();
    let same = || (Kind::Text, None, cells.to_vec(), None);
    if filled.is_empty() || cells.iter().any(|c| c.trim().starts_with('=')) {
        return same();
    }
    if let Some(order) = date_order(&filled) {
        let converted: Option<Vec<String>> = cells
            .iter()
            .map(|c| {
                let t = c.trim();
                if t.is_empty() {
                    Some(String::new())
                } else {
                    to_iso(t, order)
                }
            })
            .collect();
        if let Some(c) = converted {
            return (Kind::Date, None, c, None);
        }
        return same();
    }
    if filled
        .iter()
        .all(|c| c.ends_with('%') && parse_percent(c).is_some())
    {
        return (Kind::Percent, None, cells.to_vec(), None);
    }
    // In a file that separates cells with `;`, "1,200" is 1.2: a decimal comma.
    if semicolon
        && filled.iter().any(|c| c.contains(','))
        && filled
            .iter()
            .all(|c| parse_number(&c.replace(',', ".")).is_some())
    {
        return (Kind::Text, None, cells.to_vec(), Some(DECIMAL_COMMA));
    }
    if filled.iter().all(|c| parse_number(c).is_some()) {
        // 1.200 could be one thousand two hundred or one point two: only the writer knows.
        let dotted: Vec<&&str> = filled.iter().filter(|c| c.contains('.')).collect();
        if !dotted.is_empty() && dotted.iter().all(|c| thousands_dot(c)) {
            return (Kind::Text, None, cells.to_vec(), Some(AMBIGUOUS_DOT));
        }
        // A symbol on some cells only, or different ones, is not guessed.
        let symbols = filled
            .iter()
            .filter(|c| c.chars().any(|ch| CURRENCY_SYMBOLS.contains(&ch)))
            .count();
        if symbols > 0 && common_symbol(&filled).is_none() {
            return same();
        }
        return match common_symbol(&filled) {
            Some(sym) => (Kind::Money, Some(sym.to_string()), cells.to_vec(), None),
            None => (Kind::Number, None, cells.to_vec(), None),
        };
    }
    same()
}

// ---------------------------------------------------------------------------------------------
// One sheet
// ---------------------------------------------------------------------------------------------

/// A sheet ready to be written.
struct Sheet {
    name: String,
    cols: Vec<Col>,
    cells: Vec<Vec<Cell>>,
    totals: bool,
    charts: Vec<ChartIn>,
}

/// A sheet name Excel accepts.
fn clean_sheet_name(raw: &str, number: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if "[]:*?/\\".contains(c) || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('\'').trim();
    let name: String = trimmed.chars().take(MAX_SHEET_NAME).collect();
    if name.trim().is_empty() {
        format!("Sheet{number}")
    } else {
        name.trim().to_owned()
    }
}

fn check_currency(c: &str) -> Result<(), AgentError> {
    if c.is_empty() || c.chars().count() > 8 || c.chars().any(|ch| ch == '"' || ch.is_control()) {
        return Err(err(format!(
            "currency \"{c}\" is not a short symbol like $, € or ₫"
        )));
    }
    Ok(())
}

fn column_from(
    c: &ColumnIn,
    kind: Kind,
    at: &dyn Fn(&str) -> AgentError,
) -> Result<Col, AgentError> {
    let header = c.header.replace(['\n', '\r'], " ").trim().to_owned();
    if header.is_empty() {
        return Err(at("a column header is empty"));
    }
    if header.chars().count() > MAX_HEADER_CHARS {
        return Err(at(&format!(
            "a column header is longer than {MAX_HEADER_CHARS} characters"
        )));
    }
    if let Some(d) = c.decimals
        && d > 4
    {
        return Err(at(&format!("\"{header}\": decimals must be 0 to 4")));
    }
    if let Some(cur) = &c.currency {
        check_currency(cur)?;
    }
    let currency = c.currency.clone().filter(|_| kind == Kind::Money);
    let total = match c
        .total
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None => None,
        Some("sum") => Some(Total::Sum),
        Some("average") => Some(Total::Average),
        Some("none") => Some(Total::None),
        Some(other) => {
            return Err(at(&format!(
                "\"{header}\": total \"{other}\" is not sum, average or none"
            )));
        }
    };
    if total.is_some_and(|t| t != Total::None) && !kind.numeric() {
        return Err(at(&format!(
            "\"{header}\": only number, money and percent columns have a total"
        )));
    }
    Ok(Col {
        header,
        kind,
        currency,
        decimals: c.decimals,
        width: c.width.map(|w| w.clamp(4.0, 100.0)),
        // A sum under percentages means little, so they get no total unless asked.
        total: total.unwrap_or(match kind {
            Kind::Number | Kind::Money => Total::Sum,
            _ => Total::None,
        }),
    })
}

/// What `build_sheets` found besides the sheets.
#[derive(Default)]
struct Found {
    bad_cells: usize,
    not_formulas: usize,
    notes: Vec<String>,
}

/// The checked sheets.
fn build_sheets(
    input: Input,
    ops: Option<&FileOps>,
    ctx: &ToolContext,
) -> Result<(Vec<Sheet>, Found), AgentError> {
    if input.sheets.is_empty() {
        return Err(err("`sheets` is empty: give at least one sheet"));
    }
    if input.sheets.len() > MAX_SHEETS {
        return Err(err(format!(
            "too many sheets ({}, limit {MAX_SHEETS}); merge some",
            input.sheets.len()
        )));
    }
    let (mut sheets, mut found, mut cell_count) = (Vec::new(), Found::default(), 0usize);
    let mut names: HashSet<String> = HashSet::new();
    for (i, s) in input.sheets.into_iter().enumerate() {
        let name = clean_sheet_name(&s.name, i + 1);
        if !names.insert(name.to_lowercase()) {
            return Err(err(format!(
                "two sheets are named \"{name}\"; names must differ"
            )));
        }
        let at = |msg: &str| err(format!("sheet \"{name}\": {msg}"));
        let from_csv = s.rows_path.is_some();
        let mut semicolon = false;
        let mut raw: Vec<Vec<Value>> = match (s.rows, &s.rows_path) {
            (Some(_), Some(_)) => return Err(at("give `rows` or `rows_path`, not both")),
            (None, None) => return Err(at("give `rows` or `rows_path`")),
            (Some(rows), None) => rows,
            (None, Some(rel)) => {
                if !has_ext(rel, &["csv", "tsv"]) {
                    return Err(at("`rows_path` must name a .csv or .tsv file"));
                }
                let bytes = read_input(ops, ctx, rel, super::MAX_INPUT_BYTES)?;
                let (text, utf8) = super::decode_text(&bytes);
                if !utf8 {
                    found.notes.push(format!(
                        "`{rel}` is not UTF-8; it was read as Windows-1252."
                    ));
                }
                let first = text.lines().next().unwrap_or("");
                semicolon = first.matches(';').count() > first.matches(',').count();
                super::parse_csv_as(&text, has_ext(rel, &["tsv"]))
                    .into_iter()
                    .map(|r| r.into_iter().map(Value::String).collect())
                    .collect()
            }
        };
        let given: Vec<ColumnIn> = match s.columns {
            Some(c) if !c.is_empty() => c,
            Some(_) => return Err(at("`columns` is empty")),
            None if from_csv => {
                if raw.is_empty() {
                    return Err(at("the CSV file is empty"));
                }
                let header = raw.remove(0);
                header
                    .iter()
                    .enumerate()
                    .map(|(c, v)| ColumnIn {
                        header: v
                            .as_str()
                            .map(str::trim)
                            .filter(|h| !h.is_empty())
                            .map_or_else(|| format!("Column {}", c + 1), str::to_owned),
                        kind: None,
                        currency: None,
                        decimals: None,
                        width: None,
                        total: None,
                    })
                    .collect()
            }
            None => return Err(at("`columns` is needed (only a CSV file may do without)")),
        };
        if given.is_empty() || given.len() > MAX_COLUMNS {
            return Err(at(&format!("needs 1 to {MAX_COLUMNS} columns")));
        }
        // A CSV file that repeats its header line is fine when the columns are given.
        if from_csv
            && raw.first().is_some_and(|r| {
                r.len() == given.len()
                    && r.iter().zip(&given).all(|(a, b)| {
                        a.as_str()
                            .is_some_and(|a| a.trim().eq_ignore_ascii_case(b.header.trim()))
                    })
            })
        {
            raw.remove(0);
        }
        if raw.is_empty() {
            return Err(at("has no rows"));
        }
        cell_count += (raw.len() + 1 + usize::from(s.totals)) * given.len();
        if cell_count > MAX_CELLS {
            return Err(err(format!(
                "the workbook would have more than {MAX_CELLS} cells; send fewer rows or sheets"
            )));
        }
        // Columns without a type: guessed from a CSV file, text otherwise.
        let mut texts: Vec<Vec<Value>> = raw;
        let mut cols = Vec::new();
        for (c, g) in given.iter().enumerate() {
            let kind = match g.kind {
                Some(k) => k,
                None if from_csv => {
                    let column: Vec<String> = texts
                        .iter()
                        .map(|r| r.get(c).and_then(Value::as_str).unwrap_or("").to_owned())
                        .collect();
                    let (kind, currency, converted, note) = sniff(&column, semicolon);
                    if let Some(note) = note {
                        found.notes.push(format!(
                            "column \"{}\" was kept as text: {note}. Pass `columns` with a type to change that.",
                            g.header.trim()
                        ));
                    }
                    for (r, v) in converted.into_iter().enumerate() {
                        if let Some(cell) = texts[r].get_mut(c) {
                            *cell = Value::String(v);
                        }
                    }
                    let mut col = g.clone();
                    col.currency = col.currency.or(currency);
                    cols.push(column_from(&col, kind, &at)?);
                    continue;
                }
                None => Kind::Text,
            };
            cols.push(column_from(g, kind, &at)?);
        }
        let mut seen = HashSet::new();
        for c in &cols {
            if !seen.insert(c.header.to_lowercase()) {
                return Err(at(&format!(
                    "the header \"{}\" appears twice; headers must differ",
                    c.header
                )));
            }
        }
        let mut cells = Vec::with_capacity(texts.len());
        for (r, row) in texts.iter().enumerate() {
            if row.len() > cols.len() {
                return Err(at(&format!(
                    "row {} has {} cells but there are {} columns",
                    r + 1,
                    row.len(),
                    cols.len()
                )));
            }
            let mut out = Vec::with_capacity(cols.len());
            for (c, col) in cols.iter().enumerate() {
                let (cell, fit) = row.get(c).map_or((Cell::Empty, Fit::Fine), |v| {
                    to_cell(col.kind, v, !from_csv)
                });
                if let Cell::Text(t) = &cell
                    && t.chars().count() > MAX_CELL_CHARS
                {
                    return Err(at(&format!(
                        "the cell in row {}, column \"{}\" is longer than {MAX_CELL_CHARS} characters",
                        r + 1,
                        col.header
                    )));
                }
                match fit {
                    Fit::Bad => found.bad_cells += 1,
                    Fit::NotAFormula => found.not_formulas += 1,
                    Fit::Fine => {}
                }
                out.push(cell);
            }
            cells.push(out);
        }
        let charts: Vec<ChartIn> = s.chart.into_iter().chain(s.charts).collect();
        sheets.push(Sheet {
            name,
            cols,
            cells,
            totals: s.totals,
            charts,
        });
    }
    Ok((sheets, found))
}

/// What writing a sheet produced.
struct SheetResult {
    rows: usize,
    /// Column header, kind of total and its value, for each total that is stored.
    totals: Vec<(String, Total, f64)>,
    /// Formulas and totals whose value could not be worked out here (Excel will).
    unevaluated: usize,
}

/// The values of the numeric cells and of the formulas that [`calc`] can work out for sure, and
/// how many formulas are left.
fn compute_values(sheet: &Sheet) -> (HashMap<Pos, f64>, HashSet<Pos>) {
    let (mut values, mut pending) = (HashMap::new(), HashSet::new());
    let (mut text, mut hard) = (HashSet::new(), HashSet::new());
    let totals_row = sheet.cells.len() as u32 + 1;
    for c in 0..sheet.cols.len() as u16 {
        text.insert((0, c));
        if sheet.totals {
            hard.insert((totals_row, c));
        }
    }
    for (r, row) in sheet.cells.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            let at = (r as u32 + 1, c as u16);
            match cell {
                Cell::Number(n) => {
                    values.insert(at, *n);
                }
                Cell::Formula(_) => {
                    pending.insert(at);
                }
                Cell::Text(_) => {
                    text.insert(at);
                }
                Cell::Date(..) => {
                    hard.insert(at);
                }
                Cell::Empty => {}
            }
        }
    }
    let budget = StdCell::new(calc::LOOKUP_BUDGET);
    for _ in 0..EVAL_PASSES {
        let mut progress = false;
        for (r, row) in sheet.cells.iter().enumerate() {
            for (c, cell) in row.iter().enumerate() {
                let at = (r as u32 + 1, c as u16);
                let Cell::Formula(f) = cell else { continue };
                if !pending.contains(&at) {
                    continue;
                }
                let grid = calc::Grid {
                    values: &values,
                    pending: &pending,
                    text: &text,
                    hard: &hard,
                    budget: &budget,
                };
                if let Some(v) = calc::evaluate(f, &grid) {
                    values.insert(at, v);
                    pending.remove(&at);
                    progress = true;
                }
            }
        }
        if !progress {
            break;
        }
    }
    (values, pending)
}

/// A number as the text of a stored formula result.
fn result_text(v: f64) -> String {
    if v == 0.0 { "0".into() } else { format!("{v}") }
}

/// A number with thousands separators and exactly `decimals` decimals ("9,000.00").
fn grouped(n: f64, decimals: usize) -> String {
    let text = format!("{:.*}", decimals, n.abs());
    let (int, frac) = text.split_once('.').unwrap_or((&text, ""));
    let mut out = String::new();
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    if n < 0.0 && text.chars().any(|c| c.is_ascii_digit() && c != '0') {
        out.insert(0, '-');
    }
    out
}

/// The text a number shows as in a column (what its number format makes of it).
fn shown(col: &Col, n: f64) -> String {
    match col.kind {
        Kind::Money => {
            let sym = col.currency.as_deref().unwrap_or("");
            let d = col.decimals.map_or_else(
                || usize::from(!WHOLE_CURRENCIES.contains(&sym)) * 2,
                usize::from,
            );
            if SUFFIX_CURRENCIES.contains(&sym) {
                format!("{} {sym}", grouped(n, d))
            } else {
                format!("{sym}{}", grouped(n, d))
            }
        }
        Kind::Percent => format!(
            "{}%",
            grouped(n * 100.0, usize::from(col.decimals.unwrap_or(1)))
        ),
        Kind::Number => match col.decimals {
            Some(d) => grouped(n, d.into()),
            None => format!("{n}").chars().take(12).collect(),
        },
        _ => format!("{n}"),
    }
}

/// Characters of width a column needs: the longest of its header (bold, with the filter button),
/// its cells and its totals as they are shown, with room around them.
fn column_width(
    sheet: &Sheet,
    c: usize,
    values: &HashMap<Pos, f64>,
    totals: &[(usize, f64)],
) -> f64 {
    let col = &sheet.cols[c];
    if let Some(w) = col.width {
        return w;
    }
    let mut longest = (col.header.chars().count() as f64) * BOLD_FACTOR + FILTER_PADDING;
    let mut widen = |len: usize| longest = longest.max(len as f64 + CELL_PADDING);
    for (r, row) in sheet.cells.iter().take(WIDTH_SAMPLE_ROWS).enumerate() {
        match &row[c] {
            Cell::Empty => {}
            Cell::Text(t) => widen(t.lines().map(|l| l.chars().count()).max().unwrap_or(0)),
            Cell::Number(n) => widen(shown(col, *n).chars().count()),
            Cell::Date(_, _, _, t) => widen(match t {
                Some((_, _, s)) if *s != 0 => DATE_SECONDS_FORMAT.len(),
                Some(_) => DATE_TIME_FORMAT.len(),
                None => DATE_FORMAT.len(),
            }),
            Cell::Formula(_) => match values.get(&(r as u32 + 1, c as u16)) {
                Some(v) => widen(shown(col, *v).chars().count()),
                None => widen(UNKNOWN_FORMULA_CHARS),
            },
        }
    }
    for (tc, v) in totals {
        if *tc == c {
            // The totals row is bold.
            widen((shown(col, *v).chars().count() as f64 * BOLD_FACTOR).ceil() as usize);
        }
    }
    if sheet.totals && c == 0 {
        widen("Total".len());
    }
    longest.clamp(MIN_WIDTH, MAX_WIDTH)
}

fn xerr(e: rust_xlsxwriter::XlsxError) -> AgentError {
    err(format!("could not build the workbook: {e}"))
}

/// Escape a column name the way Excel's structured references need.
fn table_ref_name(header: &str) -> String {
    header
        .replace('\'', "''")
        .replace('#', "'#")
        .replace(']', "']")
        .replace('[', "'[")
}

/// The formula of a totals cell.
fn total_formula(kind: Total, header: &str) -> String {
    let f = if kind == Total::Average {
        "AVERAGE"
    } else {
        "SUM"
    };
    format!("{f}([{}])", table_ref_name(header))
}

fn write_sheet(
    ws: &mut Worksheet,
    sheet: &Sheet,
    number: usize,
) -> Result<SheetResult, AgentError> {
    ws.set_name(&sheet.name).map_err(xerr)?;
    // A formula whose value is not known stores no value, rather than a 0.
    ws.set_formula_result_default("");
    let ncols = sheet.cols.len();
    let nrows = sheet.cells.len();
    let (values, pending) = compute_values(sheet);
    let header_format = Format::new()
        .set_bold()
        .set_font_color(Color::White)
        .set_background_color(Color::RGB(ACCENT))
        .set_align(FormatAlign::Left);
    let mut totals = Vec::new();
    let mut unevaluated = pending.len();
    let mut columns = Vec::new();
    for (c, col) in sheet.cols.iter().enumerate() {
        let mut tc = TableColumn::new()
            .set_header(&col.header)
            .set_header_format(&header_format)
            .set_format(col.format());
        if sheet.totals {
            if col.total != Total::None {
                tc = tc.set_total_function(TableFunction::Custom(Formula::new(total_formula(
                    col.total,
                    &col.header,
                ))));
                // The value is stored only when every number in the column is known.
                let waiting = (1..=nrows as u32).any(|r| pending.contains(&(r, c as u16)));
                let nums: Vec<f64> = (1..=nrows as u32)
                    .filter_map(|r| values.get(&(r, c as u16)).copied())
                    .collect();
                let value = match col.total {
                    _ if waiting => None,
                    Total::Sum => Some(nums.iter().sum::<f64>()),
                    Total::Average => {
                        (!nums.is_empty()).then(|| nums.iter().sum::<f64>() / nums.len() as f64)
                    }
                    Total::None => None,
                };
                match value {
                    Some(v) => totals.push((c, col.header.clone(), col.total, v)),
                    None => unevaluated += 1,
                }
            } else if c == 0 {
                tc = tc.set_total_label("Total");
            }
        }
        columns.push(tc);
    }
    let last_row = (nrows + usize::from(sheet.totals)) as u32;
    let table = Table::new()
        .set_name(format!("Data{number}"))
        .set_style(TableStyle::Medium2)
        .set_banded_rows(true)
        .set_autofilter(true)
        .set_total_row(sheet.totals)
        .set_columns(&columns);
    for (r, row) in sheet.cells.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            let at = (r as u32 + 1, c as u16);
            let format = sheet.cols[c].format();
            match cell {
                Cell::Empty => {
                    ws.write_blank(at.0, at.1, &format).map_err(xerr)?;
                }
                Cell::Text(t) => {
                    ws.write_string(at.0, at.1, t).map_err(xerr)?;
                }
                Cell::Number(n) => {
                    ws.write_number_with_format(at.0, at.1, *n, &format)
                        .map_err(xerr)?;
                }
                Cell::Date(y, m, d, time) => {
                    let mut date = ExcelDateTime::from_ymd(*y, *m, *d).map_err(xerr)?;
                    let format = match time {
                        Some((h, mi, sec)) => {
                            date = date.and_hms(u16::from(*h), *mi, *sec).map_err(xerr)?;
                            Col::date_time_format(*sec != 0)
                        }
                        None => format,
                    };
                    ws.write_datetime_with_format(at.0, at.1, &date, &format)
                        .map_err(xerr)?;
                }
                Cell::Formula(f) => {
                    let mut formula = Formula::new(f);
                    if let Some(v) = values.get(&at) {
                        formula = formula.set_result(result_text(*v));
                    }
                    ws.write_formula_with_format(at.0, at.1, formula, &format)
                        .map_err(xerr)?;
                }
            }
        }
    }
    ws.add_table(0, 0, last_row, (ncols - 1) as u16, &table)
        .map_err(xerr)?;
    // The table wrote the totals as formulas without a value: store the computed one.
    for (c, header, kind, v) in &totals {
        let formula = Formula::new(total_formula(*kind, header)).set_result(result_text(*v));
        ws.write_formula_with_format(
            last_row,
            *c as u16,
            formula,
            &sheet.cols[*c].format().set_bold(),
        )
        .map_err(xerr)?;
    }
    ws.set_freeze_panes(1, 0).map_err(xerr)?;
    let total_values: Vec<(usize, f64)> = totals.iter().map(|(c, _, _, v)| (*c, *v)).collect();
    let mut table_chars = 0.0;
    for c in 0..ncols {
        let w = column_width(sheet, c, &values, &total_values);
        table_chars += w;
        ws.set_column_width(c as u16, w).map_err(xerr)?;
    }
    for (i, chart) in sheet.charts.iter().enumerate() {
        add_chart(ws, sheet, chart, i)?;
    }
    page_setup(ws, sheet, last_row, table_chars)?;
    Ok(SheetResult {
        rows: nrows,
        totals: totals.into_iter().map(|(_, h, k, v)| (h, k, v)).collect(),
        unevaluated,
    })
}

/// Printing: A4, landscape when the table and its charts are wider than a portrait page, one
/// page wide, the header row on every page, and the print area covering the table and charts.
fn page_setup(
    ws: &mut Worksheet,
    sheet: &Sheet,
    last_row: u32,
    table_chars: f64,
) -> Result<(), AgentError> {
    let charts = sheet.charts.len() as u32;
    let width = table_chars + if charts > 0 { 1.0 + CHART_CHARS } else { 0.0 };
    if width > PORTRAIT_CHARS {
        ws.set_landscape();
    }
    ws.set_paper_size(9); // A4
    ws.set_print_fit_to_pages(1, 0);
    ws.set_repeat_rows(0, 0).map_err(xerr)?;
    // Columns a chart covers: its width in default columns (64 px each).
    let last_col = if charts > 0 {
        (sheet.cols.len() as u16) + 1 + (CHART_CHARS / 8.0).ceil() as u16
    } else {
        (sheet.cols.len() - 1) as u16
    };
    let last = last_row.max(if charts > 0 {
        CHART_ROWS * charts + 1
    } else {
        0
    });
    ws.set_print_area(0, 0, last, last_col).map_err(xerr)?;
    Ok(())
}

/// A chart, to the right of the table (one empty column between); charts are stacked.
fn add_chart(
    ws: &mut Worksheet,
    sheet: &Sheet,
    spec: &ChartIn,
    index: usize,
) -> Result<(), AgentError> {
    let find =
        |name: &str| {
            sheet
            .cols
            .iter()
            .position(|h| h.header.eq_ignore_ascii_case(name.trim()))
            .ok_or_else(|| {
                err(format!(
                    "sheet \"{}\": the chart uses \"{name}\", which is not a column header ({})",
                    sheet.name,
                    sheet.cols.iter().map(|c| c.header.as_str()).collect::<Vec<_>>().join(", ")
                ))
            })
        };
    let kind = match spec.kind.trim().to_ascii_lowercase().as_str() {
        "bar" => ChartType::Column,
        "line" => ChartType::Line,
        "pie" => ChartType::Pie,
        other => {
            return Err(err(format!(
                "chart type \"{other}\" is not one of bar, line, pie"
            )));
        }
    };
    if spec.y.is_empty() {
        return Err(err("the chart needs at least one column in `y`"));
    }
    if kind == ChartType::Pie && spec.y.len() > 1 {
        return Err(err("a pie takes one column in `y`"));
    }
    let x = find(&spec.x)?;
    let last = sheet.cells.len() as u32;
    let mut chart = Chart::new(kind);
    let y_columns = if kind == ChartType::Pie {
        &spec.y[..1]
    } else {
        &spec.y[..]
    };
    let mut y_names: Vec<&str> = Vec::new();
    for y in y_columns {
        let y = find(y)?;
        y_names.push(&sheet.cols[y].header);
        if !sheet.cols[y].kind.numeric() {
            return Err(err(format!(
                "sheet \"{}\": the chart column \"{}\" is not a number, money or percent column",
                sheet.name, sheet.cols[y].header
            )));
        }
        chart
            .add_series()
            .set_name(&sheet.cols[y].header)
            .set_categories((sheet.name.as_str(), 1, x as u16, last, x as u16))
            .set_values((sheet.name.as_str(), 1, y as u16, last, y as u16));
    }
    let title = spec
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let x_name = &sheet.cols[x].header;
    let default_title = match y_names.as_slice() {
        [one] => format!("{one} by {x_name}"),
        [a, b] => format!("{a} and {b} by {x_name}"),
        _ => sheet.name.clone(),
    };
    chart.title().set_name(title.unwrap_or(&default_title));
    chart.legend().set_position(ChartLegendPosition::Bottom);
    ws.insert_chart(
        1 + CHART_ROWS * index as u32,
        (sheet.cols.len() + 1) as u16,
        &chart,
    )
    .map_err(xerr)?;
    Ok(())
}

/// The workbook as bytes, how it should be described, and the notes for the model.
/// What a saved workbook must hold: each sheet's name and the fewest rows (header included) its
/// used range may have.
type Expected = Vec<(String, usize)>;

/// The fewest rows a sheet's used range has once saved: the header and every row up to the last
/// one with a typed value (formulas may store no value, so they do not count).
fn min_height(sheet: &Sheet) -> usize {
    let last = sheet
        .cells
        .iter()
        .rposition(|row| {
            row.iter()
                .any(|c| matches!(c, Cell::Text(_) | Cell::Number(_) | Cell::Date(..)))
        })
        .map_or(0, |i| i + 1);
    1 + last
}

fn build_workbook(
    sheets: &[Sheet],
    found: &Found,
) -> Result<(Vec<u8>, String, Vec<String>, Expected), AgentError> {
    let mut book = Workbook::new();
    let mut results = Vec::new();
    for (i, sheet) in sheets.iter().enumerate() {
        let ws = book.add_worksheet();
        results.push(write_sheet(ws, sheet, i + 1)?);
    }
    let bytes = book.save_to_buffer().map_err(xerr)?;
    let rows: usize = results.iter().map(|r| r.rows).sum();
    let totals: Vec<&(String, Total, f64)> = results.iter().flat_map(|r| &r.totals).collect();
    let mut summary = format!(
        "{} sheet{}, {rows} row{}",
        sheets.len(),
        if sheets.len() == 1 { "" } else { "s" },
        if rows == 1 { "" } else { "s" }
    );
    match totals.as_slice() {
        [] => {}
        [(header, kind, v)] => summary.push_str(&format!(
            ", {header} {} {}",
            if *kind == Total::Average {
                "average"
            } else {
                "total"
            },
            super::format_number(*v)
        )),
        many => summary.push_str(&format!(", totals for {} columns", many.len())),
    }
    let mut notes = found.notes.clone();
    let (were, s_) = if found.bad_cells == 1 {
        ("was", "")
    } else {
        ("were", "s")
    };
    if found.bad_cells > 0 {
        notes.push(format!(
            "{} cell{s_} did not fit the column type and {were} kept as text.",
            found.bad_cells
        ));
    }
    if found.not_formulas > 0 {
        let (were, s_) = if found.not_formulas == 1 {
            ("was", "")
        } else {
            ("were", "s")
        };
        notes.push(format!(
            "{} cell{s_} starting with = {were} not a sound formula and {were} kept as text.",
            found.not_formulas
        ));
    }
    let unevaluated: usize = results.iter().map(|r| r.unevaluated).sum();
    if unevaluated > 0 {
        notes.push(format!(
            "{unevaluated} formula{} (or total{}) will show a value only once opened in Excel; read_doc shows them as =FORMULA.",
            if unevaluated == 1 { "" } else { "s" },
            if unevaluated == 1 { "" } else { "s" },
        ));
    }
    let expected = sheets
        .iter()
        .map(|s| (s.name.clone(), min_height(s)))
        .collect();
    Ok((bytes, summary, notes, expected))
}

/// Open the saved workbook again and compare it with what was written: the same sheets, in
/// order, each with at least its rows. The row count it reports is what was read from the file
/// (every row below the header, a totals row included), not what was meant to be written.
pub(super) fn check_saved(full: &std::path::Path, expected: &Expected) -> Check {
    use calamine::Reader;
    let mut book: calamine::Xlsx<_> =
        calamine::open_workbook(full).map_err(|e| format!("it does not open: {e}"))?;
    let names = book.sheet_names();
    let want: Vec<&str> = expected.iter().map(|(n, _)| n.as_str()).collect();
    if names.iter().map(String::as_str).ne(want.iter().copied()) {
        return Err(format!(
            "it opens, but its sheets are {names:?} where {want:?} were written"
        ));
    }
    let mut rows = 0;
    for (name, min) in expected {
        let range = book
            .worksheet_range(name)
            .map_err(|e| format!("sheet {name} does not read: {e}"))?;
        if range.height() < *min {
            return Err(format!(
                "it opens, but sheet {name} has {} rows where at least {min} were written",
                range.height()
            ));
        }
        rows += range.height().saturating_sub(1);
    }
    Ok(format!(
        "opens, {} sheet{}, {rows} row{}",
        expected.len(),
        if expected.len() == 1 { "" } else { "s" },
        if rows == 1 { "" } else { "s" }
    ))
}

// ---------------------------------------------------------------------------------------------
// The tool
// ---------------------------------------------------------------------------------------------

/// Makes an Excel workbook in the workspace (or, with [`FileOps`], under the home folder).
pub struct MakeXlsx(pub(crate) Option<FileOps>);

#[async_trait]
impl Tool for MakeXlsx {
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
        super::summary_for(input, "an Excel file", input.get("sheets").is_some())
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "make_xlsx".into(),
            description: "Make an Excel workbook (.xlsx). You give data; code styles it (header, \
                 filters, widths, banded rows, formats). Column `type`: text, number, money, \
                 percent (0.15 or \"15%\"), date (\"2026-03-31\"); optional `currency` (\"$\", \"€\", \
                 \"₫\"), `decimals` 0-4, `width`, `total` sum|average|none. A cell starting with = \
                 is a formula (=B2*C2). Rows inline as `rows`, or `rows_path` for a CSV in the \
                 workspace (no `columns` needed: row 1 is the header and types are guessed; CSV \
                 cells are never formulas). `totals`: true adds a total row (sum under number and \
                 money columns). `charts` [{title, type bar|line|pie, x: header, y: [number \
                 headers]}] are placed beside the table. Max 20 sheets, 200,000 cells. Never \
                 replaces a file unless `overwrite` is true. To change an existing workbook, \
                 read_doc it and rebuild it under a new name: its original formatting, charts \
                 and formulas are not kept except what you pass again. Give all rows in this one \
                 call. A bare name like budget.xlsx saves in the workspace folder. The tool \
                 opens the saved file again and says what it found: no need to read it back."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Where to save it, ending in .xlsx."},
                    "sheets": {
                        "type": "array", "minItems": 1, "maxItems": MAX_SHEETS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "columns": {"type": "array", "items": {
                                    "type": "object",
                                    "properties": {
                                        "header": {"type": "string"},
                                        "type": {"type": "string", "enum": ["text", "number", "money", "percent", "date"]},
                                        "currency": {"type": "string"},
                                        "decimals": {"type": "integer", "minimum": 0, "maximum": 4},
                                        "width": {"type": "number"},
                                        "total": {"type": "string", "enum": ["sum", "average", "none"]}
                                    },
                                    "required": ["header"]
                                }},
                                "rows": {"type": "array", "items": {"type": "array"}, "description": "One array per row, cells in column order."},
                                "rows_path": {"type": "string", "description": "A .csv file instead of rows."},
                                "totals": {"type": "boolean"},
                                "charts": {"type": "array", "items": {"type": "object", "properties": {
                                    "title": {"type": "string"},
                                    "type": {"type": "string", "enum": ["bar", "line", "pie"]},
                                    "x": {"type": "string"},
                                    "y": {"type": "array", "items": {"type": "string"}}
                                }, "required": ["type", "x", "y"]}}
                            },
                            "required": ["name"]
                        }
                    },
                    "overwrite": {"type": "boolean", "description": "Replace an existing file (default false)."}
                },
                "required": ["path", "sheets"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Making the spreadsheet.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let parsed: Input = serde_json::from_value(input)
            .map_err(|e| err(format!("the arguments are not right: {e}")))?;
        if !has_ext(&parsed.path, &["xlsx"]) {
            return Err(err("the file name must end in .xlsx"));
        }
        let (path, overwrite) = (parsed.path.clone(), parsed.overwrite);
        let (sheets, found) = build_sheets(parsed, self.0.as_ref(), ctx)?;
        // Building a big workbook is work: keep it off the async threads.
        let (bytes, summary, notes, expected) =
            tokio::task::spawn_blocking(move || build_workbook(&sheets, &found))
                .await
                .map_err(|e| err(format!("building the workbook failed: {e}")))??;
        super::save(
            self.0.as_ref(),
            ctx,
            Output {
                tool: "make_xlsx",
                noun: "the Excel file",
                rel: &path,
                overwrite,
                bytes,
                summary,
                notes,
                verify: Box::new(move |full| check_saved(full, &expected)),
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
    use std::io::Read;

    fn sample() -> Value {
        json!({
            "path": "budget.xlsx",
            "sheets": [
                {
                    "name": "Costs",
                    "columns": [
                        {"header": "Item"}, {"header": "Qty", "type": "number"},
                        {"header": "Price", "type": "money"}, {"header": "Line", "type": "money"},
                        {"header": "Due", "type": "date"}, {"header": "Share", "type": "percent"}
                    ],
                    "rows": [
                        ["Rent", 1, 9000, "=B2*C2", "2026-01-31", "60%"],
                        ["Food", 2, "1,200.50", "=B3*C3", "2026-02-15 10:30", 0.2],
                        ["Bus", 10, 100, "=B4*C4", "2026-02-30", "n/a"]
                    ],
                    "totals": true,
                    "charts": [
                        {"type": "bar", "x": "Item", "y": ["Line"], "title": "Cost by item"},
                        {"type": "pie", "x": "Item", "y": ["Qty"]}
                    ]
                },
                {"name": "Notes", "columns": [{"header": "Note"}], "rows": [["a"], ["b"]]}
            ]
        })
    }

    fn entry(path: &std::path::Path, name: &str) -> String {
        let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut s = String::new();
        z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
        s
    }

    async fn make(ctx: &ToolContext, v: Value) -> String {
        MakeXlsx(None).call(v, ctx).await.unwrap()
    }

    async fn read(ctx: &ToolContext, path: &str, extra: Value) -> String {
        let mut v = json!({"path": path});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        ReadDoc(None).call(v, ctx).await.unwrap()
    }

    #[test]
    fn cells_follow_their_column_type() {
        let c = |k, v: Value| to_cell(k, &v, true);
        assert_eq!(
            c(Kind::Money, json!("$1,234.50")),
            (Cell::Number(1234.5), Fit::Fine)
        );
        assert_eq!(
            c(Kind::Money, json!("(5)")),
            (Cell::Number(-5.0), Fit::Fine)
        );
        assert_eq!(
            c(Kind::Percent, json!("12.5%")),
            (Cell::Number(0.125), Fit::Fine)
        );
        assert_eq!(
            c(Kind::Date, json!("2026-03-31")),
            (Cell::Date(2026, 3, 31, None), Fit::Fine)
        );
        assert_eq!(
            c(Kind::Date, json!("2026-03-31T10:05:07")),
            (Cell::Date(2026, 3, 31, Some((10, 5, 7))), Fit::Fine)
        );
        assert_eq!(
            c(Kind::Number, json!("=A1+1")),
            (Cell::Formula("A1+1".into()), Fit::Fine)
        );
        assert_eq!(c(Kind::Number, json!("")), (Cell::Empty, Fit::Fine));
        assert_eq!(
            c(Kind::Text, json!(42)),
            (Cell::Text("42".into()), Fit::Fine)
        );
        for (k, v) in [
            (Kind::Number, json!("twelve")),
            (Kind::Number, json!("1,23")),
            (Kind::Number, json!("inf")),
            (Kind::Number, json!("007")),
            (Kind::Number, json!("1234567890123456789")),
            (Kind::Date, json!("2026-02-30")),
            (Kind::Date, json!("2026-01-01 25:00")),
            (Kind::Date, json!("2026-03-31T10:05:00Z")),
            (Kind::Date, json!("2026-03-31T10:05:00.5")),
            (Kind::Date, json!("2026-03-31T10:05:00+02:00")),
            (Kind::Date, json!("31/03/2026")),
            (Kind::Date, json!(45000)),
            (Kind::Money, json!([1])),
        ] {
            let (cell, fit) = c(k, v.clone());
            assert!(fit == Fit::Bad && matches!(cell, Cell::Text(_)), "{v}");
        }
        // Zero and decimals below one are numbers.
        assert_eq!(parse_number("0"), Some(0.0));
        assert_eq!(parse_number("0.5"), Some(0.5));
        assert_eq!(parse_number("€ 12"), Some(12.0));
    }

    #[test]
    fn only_sound_formulas_are_formulas() {
        for ok in [
            "B2*C2",
            "SUM(B2:B9)",
            "IF(A1>0,\"yes\",\"no\")",
            "HYPERLINK(\"https://a.b\",\"x\")",
            "A1 + 2",
            "'Monthly Budget'!B5",
            "[Unit Price]*2",
            "SUM('Q1 Data'!A1:A3)",
            "Table1[[#This Row],[Unit Price]]*2",
        ] {
            assert!(formula_ok(ok), "{ok}");
        }
        for bad in [
            "= Q1 ==",
            "A1+",
            "'Sheet!A1",
            "SUM(A1,",
            "== Q1 ==",
            " approx 5 items",
            "WEBSERVICE(\"http://x\")",
            "cmd|'/c calc'!A1",
            "HYPERLINK(\"file:///x\",\"y\")",
            "HYPERLINK(A1)",
            "SUM(A1",
            "A1)",
            "\"open",
            "IMPORTXML(1)",
            "'[other.xlsx]S'!A1",
            "",
            "()",
            "-",
            "RTD(\"x\")",
        ] {
            assert!(!formula_ok(bad), "{bad}");
        }
        let (cell, fit) = to_cell(Kind::Text, &json!("=== Q1 ==="), true);
        assert_eq!(
            (cell, fit),
            (Cell::Text("=== Q1 ===".into()), Fit::NotAFormula)
        );
        // CSV cells are never formulas.
        let (cell, fit) = to_cell(Kind::Text, &json!("=1+1"), false);
        assert_eq!((cell, fit), (Cell::Text("=1+1".into()), Fit::Fine));
    }

    #[test]
    fn csv_types_are_guessed_with_care() {
        let col = |v: &[&str]| {
            let (k, c, i, _) = sniff(
                &v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                false,
            );
            (k, c, i)
        };
        assert_eq!(col(&["1", "2.5", ""]).0, Kind::Number);
        let (k, cur, _) = col(&["$10.50", "$3"]);
        assert_eq!((k, cur.as_deref()), (Kind::Money, Some("$")));
        let (k, cur, _) = col(&["12 €", "3 €"]);
        assert_eq!((k, cur.as_deref()), (Kind::Money, Some("€")));
        assert_eq!(col(&["5%", "6.5%"]).0, Kind::Percent);
        assert_eq!(col(&["007", "010"]).0, Kind::Text, "ids keep their zeros");
        assert_eq!(
            col(&["$1", "2"]).0,
            Kind::Text,
            "mixed symbols are not guessed"
        );
        assert_eq!(col(&["=1+1", "2"]).0, Kind::Text);
        let (k, _, iso) = col(&["2026-01-02", "2026-02-03"]);
        assert_eq!((k, iso[0].as_str()), (Kind::Date, "2026-01-02"));
        // Day/month order only when a cell proves it.
        assert_eq!(col(&["03/04/2026", "05/06/2026"]).0, Kind::Text);
        let (k, _, iso) = col(&["13/04/2026", "01/05/2026"]);
        assert_eq!((k, iso[1].as_str()), (Kind::Date, "2026-05-01"));
        let (k, _, iso) = col(&["04/13/2026", "05/01/2026"]);
        assert_eq!((k, iso[1].as_str()), (Kind::Date, "2026-05-01"));
        assert_eq!(
            col(&["31/02/2026", "13/01/2026"]).0,
            Kind::Text,
            "not a real date"
        );
        assert_eq!(col(&["a", "1"]).0, Kind::Text);
        // Dots that may be thousands separators, and decimal commas, are not guessed.
        let sniffed = |v: &[&str], semi: bool| {
            let cells: Vec<String> = v.iter().map(|s| (*s).to_owned()).collect();
            let (k, _, _, note) = sniff(&cells, semi);
            (k, note.is_some())
        };
        assert_eq!(
            sniffed(&["1.200", "12.500", "-3.000"], false),
            (Kind::Text, true)
        );
        assert_eq!(sniffed(&["1.200 ₫", "500"], false), (Kind::Text, true));
        assert_eq!(
            sniffed(&["1.200", "1.25"], false),
            (Kind::Number, false),
            "one real decimal"
        );
        assert_eq!(sniffed(&["0.500", "0.250"], false), (Kind::Number, false));
        assert_eq!(sniffed(&["1,5", "2,25"], true), (Kind::Text, true));
        assert_eq!(
            sniffed(&["1,200", "3"], true),
            (Kind::Text, true),
            "a decimal comma"
        );
        assert_eq!(sniffed(&["1,200", "3"], false), (Kind::Number, false));
    }

    #[tokio::test]
    async fn write_then_read_back() {
        let tmp = TempDir::new("xlsx");
        let ctx = test_ctx(tmp.path());
        let out = make(&ctx, sample()).await;
        assert_eq!(
            out.lines().next().unwrap(),
            "Created budget.xlsx: 2 sheets, 5 rows, totals for 3 columns."
        );
        assert!(
            out.contains("2 cells did not fit the column type and were kept as text"),
            "{out}"
        );
        let text = read(&ctx, "budget.xlsx", json!({})).await;
        assert!(
            text.contains("--- sheet Costs (5 rows × 6 cols) ---"),
            "{text}"
        );
        assert!(
            text.contains("Item\tQty\tPrice\tLine\tDue\tShare"),
            "{text}"
        );
        assert!(
            text.contains("Rent\t1\t9000\t9000\t2026-01-31\t0.6"),
            "{text}"
        );
        assert!(
            text.contains("Food\t2\t1200.5\t2401\t2026-02-15 10:30\t0.2"),
            "{text}"
        );
        // Qty 13, Price 10300.5, Line 9000 + 2401 + 1000 = 12401; the percent column has no total.
        assert!(text.contains("\nTotal\t13\t10300.5\t12401\n"), "{text}");
        assert!(
            text.contains("--- sheet Notes (3 rows × 1 cols) ---"),
            "{text}"
        );
        assert!(text.contains("2026-02-30"), "kept as text");
        // Two charts, stacked.
        let dir = tmp.path().join("budget.xlsx");
        assert!(entry(&dir, "xl/charts/chart1.xml").contains("Cost by item"));
        assert!(entry(&dir, "xl/charts/chart2.xml").contains("Qty by Item"));
    }

    /// Its own check must not cry wolf: odd sheets pass it.
    #[tokio::test]
    async fn the_workbooks_own_check_passes_for_odd_sheets() {
        let tmp = TempDir::new("xlsx-check");
        let ctx = test_ctx(tmp.path());
        std::fs::write(tmp.path().join("in.csv"), "a,b\n1,2\n3,\n,\n").unwrap();
        let cols = json!([{"header": "A"}, {"header": "N", "type": "number", "total": "sum"}]);
        let cases = [
            json!([{"name": "Blank last", "columns": cols, "rows": [["x", 1], [null, null], ["", ""]]}]),
            json!([{"name": "Formulas last", "columns": cols, "rows": [["x", 1], ["=A1", "=B2*2"], ["=SUM(B2:B3)", "=UNKNOWN(1)"]], "totals": true}]),
            json!([{"name": "Only formulas", "columns": cols, "rows": [["=1+1", "=2+2"]], "totals": true}]),
            json!([{"name": "Wide, odd & 日本 sheet", "columns": cols, "rows": [["é", 1.5]]}, {"name": "Two", "rows_path": "in.csv"}]),
            json!([{"name": "Dates", "columns": [{"header": "D", "type": "date"}], "rows": [["2026-01-31"], ["31/01/2026"], ["nope"]], "totals": true}]),
        ];
        for (i, sheets) in cases.into_iter().enumerate() {
            let v = json!({"path": format!("w{i}.xlsx"), "sheets": sheets});
            let out = MakeXlsx(None).call(v.clone(), &ctx).await;
            let out = out.unwrap_or_else(|e| panic!("{v}: {e}"));
            assert!(
                out.contains("\nChecked: opens, ") && !out.contains("Check failed"),
                "{v}: {out}"
            );
        }
    }

    #[tokio::test]
    async fn formulas_are_kept_and_unknown_values_are_not_invented() {
        use calamine::{Reader, Xlsx, open_workbook};
        let tmp = TempDir::new("xlsx-f");
        let ctx = test_ctx(tmp.path());
        let out = make(
            &ctx,
            json!({"path": "f.xlsx", "sheets": [{"name": "F", "totals": true, "columns": [
                {"header": "A", "type": "number"}, {"header": "Flag", "type": "number"},
                {"header": "Dated", "type": "number"}, {"header": "Text"}],
                "rows": [[1, "=IF(A2>0,1,0)", "=A2+D2", "x"], [2, "=IF(A3>0,1,0)", "=A3*2", "y"]]}]}),
        )
        .await;
        // A is summed; Flag cannot be worked out; Dated adds a text cell, so is not stored.
        assert!(
            out.starts_with("Created f.xlsx: 1 sheet, 2 rows, A total 3."),
            "{out}"
        );
        assert!(
            out.contains("will show a value only once opened in Excel"),
            "{out}"
        );
        let mut book: Xlsx<_> = open_workbook(tmp.path().join("f.xlsx")).unwrap();
        let formulas = book.worksheet_formula("F").unwrap();
        assert_eq!(formulas.get_value((1, 1)).unwrap(), "IF(A2>0,1,0)");
        assert!(formulas.get_value((3, 0)).unwrap().contains("SUM"));
        // Read back: the unknown ones are shown as formulas, never as 0.
        let text = read(&ctx, "f.xlsx", json!({})).await;
        assert!(text.contains("1\t=IF(A2>0,1,0)\t=A2+D2\tx"), "{text}");
        assert!(text.contains("2\t=IF(A3>0,1,0)\t4\ty"), "{text}");
        assert!(text.contains("\n3\t=SUM([Flag])\t=SUM([Dated])"), "{text}");
        assert!(!text.contains("\t0\t"), "{text}");
        let both = read(&ctx, "f.xlsx", json!({"formulas": true})).await;
        assert!(both.contains("4 [=A3*2]"), "{both}");
    }

    #[tokio::test]
    async fn totals_options_and_formats() {
        let tmp = TempDir::new("xlsx-t");
        let ctx = test_ctx(tmp.path());
        let out = make(
            &ctx,
            json!({"path": "t.xlsx", "sheets": [{"name": "S", "totals": true, "columns": [
                {"header": "Name"},
                {"header": "Score", "type": "number", "total": "average", "decimals": 1},
                {"header": "Rate", "type": "percent", "decimals": 2},
                {"header": "Fee", "type": "money", "currency": "₫"},
                {"header": "Usd", "type": "money", "currency": "$", "width": 30},
                {"header": "Skip", "type": "number", "total": "none"}],
                "rows": [["a", 3, 0.5, 10000, 1, 1], ["b", 4, 0.25, 2400, 2.5, 1]]}]}),
        )
        .await;
        assert!(out.contains("totals for 3 columns"), "{out}");
        let text = read(&ctx, "t.xlsx", json!({})).await;
        assert!(text.contains("\nTotal\t3.5\t\t12400\t3.5\n"), "{text}");
        let styles = entry(&tmp.path().join("t.xlsx"), "xl/styles.xml");
        assert!(styles.contains("#,##0 &quot;₫&quot;\""), "{styles}");
        assert!(styles.contains("&quot;$&quot;#,##0.00\""), "{styles}");
        assert!(styles.contains("0.00%"), "{styles}");
        assert!(styles.contains("#,##0.0\""), "{styles}");
        let sheet = entry(&tmp.path().join("t.xlsx"), "xl/worksheets/sheet1.xml");
        assert!(sheet.contains("width=\"30.7"), "{sheet}");
        // One total names its column.
        let one = make(
            &ctx,
            json!({"path": "one.xlsx", "sheets": [{"name": "S", "totals": true,
                "columns": [{"header": "Name"}, {"header": "Amount", "type": "money"}],
                "rows": [["a", 10000], ["b", 2400]]}]}),
        )
        .await;
        assert_eq!(
            one.lines().next().unwrap(),
            "Created one.xlsx: 1 sheet, 2 rows, Amount total 12,400."
        );
    }

    #[tokio::test]
    async fn csv_without_columns_and_without_formulas() {
        let tmp = TempDir::new("xlsx-csv");
        let ctx = test_ctx(tmp.path());
        std::fs::write(
            tmp.path().join("d.csv"),
            "Name,Price,Day,Share,Id,Note\nAnn,$10.50,2026-01-02,5%,007,=1+1\n\"Bo, Jr\",$3,2026-02-03,6.5%,010,=== Q1 ===\n",
        )
        .unwrap();
        let out = make(
            &ctx,
            json!({"path": "c.xlsx", "sheets": [{"name": "D", "rows_path": "d.csv", "totals": true}]}),
        )
        .await;
        assert!(
            out.starts_with("Created c.xlsx: 1 sheet, 2 rows, Price total 13.5."),
            "{out}"
        );
        let text = read(&ctx, "c.xlsx", json!({})).await;
        assert!(
            text.contains("Ann\t10.5\t2026-01-02\t0.05\t007\t=1+1"),
            "{text}"
        );
        assert!(
            text.contains("Bo, Jr\t3\t2026-02-03\t0.065\t010\t=== Q1 ==="),
            "{text}"
        );
        // No formula was written for the "=1+1" text.
        let sheet = entry(&tmp.path().join("c.xlsx"), "xl/worksheets/sheet1.xml");
        assert!(!sheet.contains("<f>1+1</f>"), "{sheet}");
        // Given columns, a repeated header line in the file is skipped; a .tsv uses tabs.
        std::fs::write(tmp.path().join("e.tsv"), "A\tB\nx,y\t1\n").unwrap();
        let out = make(
            &ctx,
            json!({"path": "e.xlsx", "sheets": [{"name": "E", "rows_path": "e.tsv",
                "columns": [{"header": "A"}, {"header": "B", "type": "number"}]}]}),
        )
        .await;
        assert!(out.starts_with("Created e.xlsx: 1 sheet, 1 row."), "{out}");
        let text = read(&ctx, "e.xlsx", json!({})).await;
        assert!(text.contains("x,y\t1"), "{text}");
        // A Windows-1252 file is read and the model is told.
        std::fs::write(tmp.path().join("w.csv"), b"Name\nCaf\xe9\n").unwrap();
        let out = make(
            &ctx,
            json!({"path": "w.xlsx", "sheets": [{"name": "W", "rows_path": "w.csv"}]}),
        )
        .await;
        assert!(
            out.contains("not UTF-8") && out.contains("Windows-1252"),
            "{out}"
        );
        assert!(read(&ctx, "w.xlsx", json!({})).await.contains("Café"));
    }

    #[tokio::test]
    async fn limits_and_rules() {
        let tmp = TempDir::new("xlsx-rules");
        let ctx = test_ctx(tmp.path());
        let call = |v: Value| MakeXlsx(None).call(v, &ctx);
        let col = json!([{"header": "A"}]);
        let one = |rows: Value| json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": col.clone(), "rows": rows}]});
        let many: Vec<Value> = (0..21)
            .map(|i| json!({"name": format!("S{i}"), "columns": col.clone(), "rows": [["x"]]}))
            .collect();
        let e = call(json!({"path": "a.xlsx", "sheets": many}))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("too many sheets"), "{e}");
        let big: Vec<Vec<Value>> = vec![vec![json!(1)]; MAX_CELLS];
        let e = call(one(json!(big))).await.unwrap_err().to_string();
        assert!(e.contains("200000 cells"), "{e}");
        for (v, want) in [
            (one(json!([])), "has no rows"),
            (one(json!([["a", "b"]])), "row 1 has 2 cells"),
            (json!({"path": "a.txt", "sheets": []}), ".xlsx"),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": [{"header": "A"}, {"header": "a"}], "rows": [[1, 2]]}]}),
                "appears twice",
            ),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": col.clone(), "rows": [["x"]], "rows_path": "d.csv"}]}),
                "not both",
            ),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "rows": [["x"]]}]}),
                "`columns` is needed",
            ),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": col.clone(), "rows": [["x"]], "chart": {"type": "bar", "x": "Nope", "y": ["A"]}}]}),
                "not a column header",
            ),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": col.clone(), "rows": [["x"]], "chart": {"type": "bar", "x": "A", "y": ["A"]}}]}),
                "not a number",
            ),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": [{"header": "h".repeat(256)}], "rows": [["x"]]}]}),
                "255",
            ),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": [{"header": "A", "decimals": 5}], "rows": [["x"]]}]}),
                "0 to 4",
            ),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": [{"header": "A", "total": "sum"}], "rows": [["x"]]}]}),
                "only number",
            ),
            (
                json!({"path": "a.xlsx", "sheets": [{"name": "S", "columns": [{"header": "A", "type": "money", "currency": "a\"b"}], "rows": [[1]]}]}),
                "short symbol",
            ),
            (one(json!([["x".repeat(MAX_CELL_CHARS + 1)]])), "32767"),
        ] {
            let e = call(v.clone()).await.unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
        }
        for bad in ["../a.xlsx", "/etc/a.xlsx", "~/a.xlsx"] {
            let mut v = one(json!([["x"]]));
            v["path"] = json!(bad);
            assert!(call(v).await.is_err(), "{bad}");
        }
        call(one(json!([["x"]]))).await.unwrap();
        let e = call(one(json!([["y"]]))).await.unwrap_err().to_string();
        assert!(e.contains("already exists"), "{e}");
        let mut again = one(json!([["y"]]));
        again["overwrite"] = json!(true);
        let out = call(again).await.unwrap();
        assert!(out.starts_with("Replaced a.xlsx: 1 sheet, 1 row."), "{out}");
        assert!(read(&ctx, "a.xlsx", json!({})).await.contains("\ny\n"));
    }

    #[tokio::test]
    async fn chart_rules_and_semicolon_files() {
        let tmp = TempDir::new("xlsx-chart");
        let ctx = test_ctx(tmp.path());
        let cols = json!([{"header": "A"}, {"header": "B", "type": "number"}, {"header": "C", "type": "number"}]);
        let chart = |c: Value| json!({"path": "c.xlsx", "sheets": [{"name": "S", "columns": cols.clone(), "rows": [["x", 1, 2]], "chart": c}]});
        let e = MakeXlsx(None)
            .call(
                chart(json!({"type": "pie", "x": "A", "y": ["B", "C"]})),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("a pie takes one column"), "{e}");
        for (y, title) in [
            (json!(["B"]), "B by A"),
            (json!(["B", "C"]), "B and C by A"),
        ] {
            let mut v = chart(json!({"type": "bar", "x": "A", "y": y}));
            v["overwrite"] = json!(true);
            make(&ctx, v).await;
            assert!(
                entry(&tmp.path().join("c.xlsx"), "xl/charts/chart1.xml").contains(title),
                "{title}"
            );
        }
        // Three series: the sheet's name.
        let three = json!({"path": "t.xlsx", "sheets": [{"name": "Plan", "columns": [{"header": "A"}, {"header": "B", "type": "number"}, {"header": "C", "type": "number"}, {"header": "D", "type": "number"}],
            "rows": [["x", 1, 2, 3]], "chart": {"type": "line", "x": "A", "y": ["B", "C", "D"]}}]});
        make(&ctx, three).await;
        assert!(entry(&tmp.path().join("t.xlsx"), "xl/charts/chart1.xml").contains(">Plan<"));
        // A `;` file with decimal commas and a dotted-thousands column stay text, with a note.
        std::fs::write(
            tmp.path().join("v.csv"),
            "Name;Price;Dong\nA;1,5;1.200\nB;2,25;3.400\n",
        )
        .unwrap();
        let out = make(
            &ctx,
            json!({"path": "v.xlsx", "sheets": [{"name": "V", "rows_path": "v.csv"}]}),
        )
        .await;
        assert!(
            out.contains("column \"Price\" was kept as text") && out.contains("decimal comma"),
            "{out}"
        );
        assert!(
            out.contains("column \"Dong\" was kept as text") && out.contains("1.200"),
            "{out}"
        );
        let text = read(&ctx, "v.xlsx", json!({})).await;
        assert!(text.contains("A\t1,5\t1.200"), "{text}");
    }

    #[test]
    fn names_and_the_spec() {
        assert_eq!(clean_sheet_name("Q1/Q2: [plan]?", 1), "Q1 Q2   plan");
        assert_eq!(clean_sheet_name("   ", 3), "Sheet3");
        assert_eq!(clean_sheet_name(&"x".repeat(40), 1).len(), MAX_SHEET_NAME);
        let t = MakeXlsx(None);
        assert!(t.sensitive() && t.sensitive_for(&json!({"path": "a.xlsx"})));
        let spec = t.spec();
        assert_eq!(spec.name, "make_xlsx");
        assert!(spec.description.contains("new name"));
        assert!(spec.description.len() < 1800, "{}", spec.description.len());
    }

    /// Writes a sample for opening in Excel or Quick Look by hand.
    /// Run with `cargo test -p emily-agent tools::office -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "writes sample files for opening by hand"]
    async fn xlsx_sample_for_excel() {
        let dir = std::env::temp_dir().join("emily-office-samples");
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = test_ctx(&dir);
        let mut v = sample();
        v["overwrite"] = json!(true);
        println!("{}", make(&ctx, v).await);
        println!("open {}", dir.join("budget.xlsx").display());
    }
}
