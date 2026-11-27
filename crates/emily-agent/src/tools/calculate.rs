//! `calculate` (exact-ish arithmetic with a hand-written parser) and `convert_units`
//! (length, mass, volume, temperature, speed, area, data, time, energy, pressure).
//!
//! Both tools are pure: no I/O, instant, safe to run in any turn.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext, str_field};
use crate::error::AgentError;

/// Longest expression accepted, in characters.
const MAX_EXPR_CHARS: usize = 500;
/// Deepest nesting of parentheses / unary operators / power chains.
const MAX_DEPTH: usize = 100;

// ---------------------------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------------------------

/// Insert thousands separators into a string of ASCII digits.
fn group_digits(int: &str) -> String {
    let mut out = String::with_capacity(int.len() + int.len() / 3);
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Format `x` for speaking with up to `sig` significant digits: no trailing zeros, integers
/// without ".0", thousands separators ("12,345.678"). Very large or tiny magnitudes use
/// scientific notation ("1.5e-9").
pub(crate) fn format_sig(x: f64, sig: usize) -> String {
    if !x.is_finite() {
        return "undefined".into();
    }
    if x == 0.0 {
        return "0".into();
    }
    let sign = if x < 0.0 { "-" } else { "" };
    let a = x.abs();
    if a.fract() == 0.0 && a < 1e15 {
        return format!("{sign}{}", group_digits(&format!("{a:.0}")));
    }
    let sci = format!("{:.*e}", sig.clamp(1, 17) - 1, a);
    let Some((mant, exp)) = sci.split_once('e') else {
        return format!("{sign}{sci}");
    };
    let exp: i32 = exp.parse().unwrap_or(0);
    let mut digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    if !(-7..21).contains(&exp) {
        let (first, rest) = digits.split_at(1);
        let frac = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        return format!("{sign}{first}{frac}e{exp}");
    }
    let (int, frac) = if exp >= 0 {
        let int_len = exp as usize + 1;
        if digits.len() <= int_len {
            (
                format!("{digits}{}", "0".repeat(int_len - digits.len())),
                String::new(),
            )
        } else {
            let (i, f) = digits.split_at(int_len);
            (i.to_owned(), f.to_owned())
        }
    } else {
        (
            "0".to_owned(),
            format!("{}{digits}", "0".repeat((-exp - 1) as usize)),
        )
    };
    let frac = if frac.is_empty() {
        String::new()
    } else {
        format!(".{frac}")
    };
    format!("{sign}{}{frac}", group_digits(&int))
}

/// [`format_sig`] with the default 10 significant digits.
pub(crate) fn format_number(x: f64) -> String {
    format_sig(x, 10)
}

// ---------------------------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
    Comma,
    End,
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    /// 1-based character position.
    pos: usize,
}

fn syntax(pos: usize, msg: impl std::fmt::Display) -> String {
    format!("Syntax error at position {pos}: {msg}")
}

/// Whether the comma at `chars[i]` is a thousands separator: it follows a digit run of 1 to 3
/// digits (since the number start or the previous separator) and is followed by exactly 3
/// digits and then no further digit.
fn is_thousands_comma(chars: &[char], i: usize, run: usize) -> bool {
    if !(1..=3).contains(&run) {
        return false;
    }
    let digit = |k: usize| chars.get(k).is_some_and(char::is_ascii_digit);
    digit(i + 1) && digit(i + 2) && digit(i + 3) && !digit(i + 4)
}

fn lex_number(chars: &[char], start: usize) -> Result<(f64, usize), String> {
    let mut i = start;
    let mut s = String::new();
    let mut run = 0usize;
    // Integer part, with `_` and thousands-comma separators.
    while let Some(&c) = chars.get(i) {
        if c.is_ascii_digit() {
            s.push(c);
            run += 1;
        } else if c == '_' && run > 0 && chars.get(i + 1).is_some_and(char::is_ascii_digit) {
            // grouping underscore: skipped, group length no longer meaningful
            run = 4;
        } else if c == ',' && is_thousands_comma(chars, i, run) {
            run = 0;
        } else {
            break;
        }
        i += 1;
    }
    if chars.get(i) == Some(&'.') {
        s.push('.');
        i += 1;
        while let Some(&c) = chars.get(i) {
            if c.is_ascii_digit() {
                s.push(c);
            } else if c == '_' && chars.get(i + 1).is_some_and(char::is_ascii_digit) {
                // skipped
            } else {
                break;
            }
            i += 1;
        }
    }
    if s == "." {
        return Err(syntax(start + 1, "a lone `.` is not a number"));
    }
    if matches!(chars.get(i), Some('e' | 'E')) {
        let sign = matches!(chars.get(i + 1), Some('+' | '-'));
        let d = i + 1 + usize::from(sign);
        if chars.get(d).is_some_and(char::is_ascii_digit) {
            s.push('e');
            if sign && let Some(&c) = chars.get(i + 1) {
                s.push(c);
            }
            i = d;
            while let Some(&c) = chars.get(i) {
                if !c.is_ascii_digit() {
                    break;
                }
                s.push(c);
                i += 1;
            }
        }
    }
    match s.parse::<f64>() {
        Ok(v) if v.is_finite() => Ok((v, i)),
        Ok(_) => Err(syntax(start + 1, "number is too large")),
        Err(_) => Err(syntax(start + 1, format!("invalid number `{s}`"))),
    }
}

fn lex(expr: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = expr.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let pos = i + 1;
        let simple = match c {
            c if c.is_whitespace() => {
                i += 1;
                continue;
            }
            '+' => Some(Tok::Plus),
            '-' | '\u{2212}' => Some(Tok::Minus),
            '*' | '\u{00d7}' => Some(Tok::Star),
            '/' | '\u{00f7}' => Some(Tok::Slash),
            '%' => Some(Tok::Percent),
            '^' => Some(Tok::Caret),
            '(' => Some(Tok::LParen),
            ')' => Some(Tok::RParen),
            ',' => Some(Tok::Comma),
            _ => None,
        };
        if let Some(mut tok) = simple {
            i += 1;
            // `**` is a common spelling of `^`.
            if tok == Tok::Star && chars.get(i) == Some(&'*') {
                tok = Tok::Caret;
                i += 1;
            }
            toks.push(Token { tok, pos });
        } else if c.is_ascii_digit()
            || (c == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let (v, next) = lex_number(&chars, i)?;
            toks.push(Token {
                tok: Tok::Num(v),
                pos,
            });
            i = next;
        } else if c.is_alphabetic() {
            let start = i;
            while chars
                .get(i)
                .is_some_and(|c| c.is_alphanumeric() || *c == '_')
            {
                i += 1;
            }
            let name: String = chars[start..i].iter().collect::<String>().to_lowercase();
            toks.push(Token {
                tok: Tok::Ident(name),
                pos,
            });
        } else {
            return Err(syntax(pos, format!("unexpected character `{c}`")));
        }
    }
    toks.push(Token {
        tok: Tok::End,
        pos: chars.len() + 1,
    });
    Ok(toks)
}

// ---------------------------------------------------------------------------------------------
// Parser / evaluator
// ---------------------------------------------------------------------------------------------

struct Parser {
    toks: Vec<Token>,
    i: usize,
    depth: usize,
}

type Res = Result<f64, String>;

/// Reject NaN and infinity with a readable reason.
fn finite(x: f64, pos: usize) -> Res {
    if x.is_nan() {
        Err(format!(
            "Math error at position {pos}: the result is not a real number"
        ))
    } else if x.is_infinite() {
        Err(format!(
            "Math error at position {pos}: the result is too large"
        ))
    } else {
        Ok(x)
    }
}

/// Treat float noise from cancellation (0.3 - 0.1 - 0.2) as zero.
fn cancel_noise(r: f64, a: f64, b: f64) -> f64 {
    if r != 0.0 && r.abs() < 1e-12 * a.abs().max(b.abs()) {
        0.0
    } else {
        r
    }
}

impl Parser {
    fn peek(&self) -> &Token {
        // `toks` always ends with `End`, and `i` never moves past it.
        &self.toks[self.i.min(self.toks.len() - 1)]
    }

    fn advance(&mut self) -> Token {
        let t = self.peek().clone();
        if t.tok != Tok::End {
            self.i += 1;
        }
        t
    }

    fn describe(tok: &Tok) -> String {
        match tok {
            Tok::Num(_) => "a number".into(),
            Tok::Ident(n) => format!("`{n}`"),
            Tok::Plus => "`+`".into(),
            Tok::Minus => "`-`".into(),
            Tok::Star => "`*`".into(),
            Tok::Slash => "`/`".into(),
            Tok::Percent => "`%`".into(),
            Tok::Caret => "`^`".into(),
            Tok::LParen => "`(`".into(),
            Tok::RParen => "`)`".into(),
            Tok::Comma => "`,`".into(),
            Tok::End => "the end of the expression".into(),
        }
    }

    fn expect(&mut self, want: &Tok, what: &str) -> Result<(), String> {
        let t = self.peek().clone();
        if &t.tok == want {
            self.advance();
            Ok(())
        } else {
            Err(syntax(
                t.pos,
                format!("expected {what} but found {}", Self::describe(&t.tok)),
            ))
        }
    }

    fn expr(&mut self) -> Res {
        let mut left = self.term()?;
        loop {
            let t = self.peek().clone();
            match t.tok {
                Tok::Plus => {
                    self.advance();
                    let r = self.term()?;
                    left = finite(cancel_noise(left + r, left, r), t.pos)?;
                }
                Tok::Minus => {
                    self.advance();
                    let r = self.term()?;
                    left = finite(cancel_noise(left - r, left, r), t.pos)?;
                }
                _ => return Ok(left),
            }
        }
    }

    fn term(&mut self) -> Res {
        let mut left = self.unary()?;
        loop {
            let t = self.peek().clone();
            match t.tok {
                Tok::Star => {
                    self.advance();
                    let r = self.unary()?;
                    left = finite(left * r, t.pos)?;
                }
                Tok::Slash => {
                    self.advance();
                    let r = self.unary()?;
                    if r == 0.0 {
                        return Err(format!(
                            "Math error at position {}: division by zero",
                            t.pos
                        ));
                    }
                    left = finite(left / r, t.pos)?;
                }
                Tok::Percent => {
                    self.advance();
                    let r = self.unary()?;
                    if r == 0.0 {
                        return Err(format!("Math error at position {}: modulo by zero", t.pos));
                    }
                    left = finite(left % r, t.pos)?;
                }
                _ => return Ok(left),
            }
        }
    }

    fn unary(&mut self) -> Res {
        self.depth += 1;
        let t = self.peek().clone();
        if self.depth > MAX_DEPTH {
            return Err(syntax(t.pos, "expression is nested too deeply"));
        }
        let out = match t.tok {
            Tok::Minus => {
                self.advance();
                self.unary().map(|v| -v)
            }
            Tok::Plus => {
                self.advance();
                self.unary()
            }
            _ => self.power(),
        };
        self.depth -= 1;
        out
    }

    /// `atom ('^' unary)?`; the right operand is a unary, which makes `^` right-associative
    /// and lets `2^-3` work, while `-2^2` is `-(2^2)`.
    fn power(&mut self) -> Res {
        let base = self.atom()?;
        let t = self.peek().clone();
        if t.tok != Tok::Caret {
            return Ok(base);
        }
        self.advance();
        let exp = self.unary()?;
        if base == 0.0 && exp < 0.0 {
            return Err(format!(
                "Math error at position {}: division by zero",
                t.pos
            ));
        }
        finite(base.powf(exp), t.pos)
    }

    fn atom(&mut self) -> Res {
        let t = self.advance();
        match t.tok {
            Tok::Num(v) => Ok(v),
            Tok::LParen => {
                let v = self.expr()?;
                self.expect(&Tok::RParen, "`)`")?;
                Ok(v)
            }
            Tok::Ident(name) => {
                if self.peek().tok == Tok::LParen {
                    self.advance();
                    let args = self.args()?;
                    apply(&name, &args, t.pos)
                } else {
                    match name.as_str() {
                        "pi" => Ok(std::f64::consts::PI),
                        "e" => Ok(std::f64::consts::E),
                        n if is_function(n) => Err(syntax(
                            self.peek().pos,
                            format!("expected `(` after function `{n}`"),
                        )),
                        n => Err(format!("Unknown name `{n}` at position {}", t.pos)),
                    }
                }
            }
            other => Err(syntax(
                t.pos,
                format!(
                    "expected a number or `(` but found {}",
                    Self::describe(&other)
                ),
            )),
        }
    }

    fn args(&mut self) -> Result<Vec<f64>, String> {
        let mut args = Vec::new();
        if self.peek().tok == Tok::RParen {
            self.advance();
            return Ok(args);
        }
        loop {
            args.push(self.expr()?);
            let t = self.peek().clone();
            match t.tok {
                Tok::Comma => {
                    self.advance();
                }
                Tok::RParen => {
                    self.advance();
                    return Ok(args);
                }
                other => {
                    return Err(syntax(
                        t.pos,
                        format!("expected `,` or `)` but found {}", Self::describe(&other)),
                    ));
                }
            }
        }
    }
}

const FUNCTIONS: &[&str] = &[
    "sqrt", "cbrt", "abs", "round", "floor", "ceil", "ln", "log", "log2", "exp", "sin", "cos",
    "tan", "asin", "acos", "atan", "min", "max",
];

fn is_function(name: &str) -> bool {
    FUNCTIONS.contains(&name)
}

/// Apply function `name` to `args`; `pos` is the position of the function name.
fn apply(name: &str, args: &[f64], pos: usize) -> Res {
    if !is_function(name) {
        return Err(format!("Unknown function `{name}` at position {pos}"));
    }
    let arity = |lo: usize, hi: usize| -> Result<(), String> {
        if (lo..=hi).contains(&args.len()) {
            Ok(())
        } else if lo == hi {
            Err(format!(
                "Function `{name}` at position {pos} takes {lo} argument{}, got {}",
                if lo == 1 { "" } else { "s" },
                args.len()
            ))
        } else {
            Err(format!(
                "Function `{name}` at position {pos} takes {lo} to {hi} arguments, got {}",
                args.len()
            ))
        }
    };
    let domain = |ok: bool, what: &str| -> Result<(), String> {
        if ok {
            Ok(())
        } else {
            Err(format!("Math error at position {pos}: {name} {what}"))
        }
    };
    let x = args.first().copied().unwrap_or(0.0);
    let r = match name {
        "min" | "max" => {
            if args.is_empty() {
                return Err(format!(
                    "Function `{name}` at position {pos} needs at least 1 argument"
                ));
            }
            let pick = if name == "min" { f64::min } else { f64::max };
            args.iter().copied().reduce(pick).unwrap_or(0.0)
        }
        "round" => {
            arity(1, 2)?;
            match args.get(1) {
                None => x.round(),
                Some(&d) => {
                    domain(
                        d.fract() == 0.0 && (0.0..=15.0).contains(&d),
                        "needs 0 to 15 decimal places",
                    )?;
                    let m = 10f64.powi(d as i32);
                    (x * m).round() / m
                }
            }
        }
        _ => {
            arity(1, 1)?;
            match name {
                "sqrt" => {
                    domain(x >= 0.0, "needs a non-negative number")?;
                    x.sqrt()
                }
                "cbrt" => x.cbrt(),
                "abs" => x.abs(),
                "floor" => x.floor(),
                "ceil" => x.ceil(),
                "ln" => {
                    domain(x > 0.0, "needs a positive number")?;
                    x.ln()
                }
                "log" => {
                    domain(x > 0.0, "needs a positive number")?;
                    x.log10()
                }
                "log2" => {
                    domain(x > 0.0, "needs a positive number")?;
                    x.log2()
                }
                "exp" => x.exp(),
                "sin" => snap_zero(x.sin()),
                "cos" => snap_zero(x.cos()),
                "tan" => snap_zero(x.tan()),
                "asin" => {
                    domain((-1.0..=1.0).contains(&x), "needs a number between -1 and 1")?;
                    x.asin()
                }
                "acos" => {
                    domain((-1.0..=1.0).contains(&x), "needs a number between -1 and 1")?;
                    x.acos()
                }
                _ => x.atan(),
            }
        }
    };
    finite(r, pos)
}

/// sin(pi) is 1.2e-16 in floating point; speak it as 0.
fn snap_zero(x: f64) -> f64 {
    if x.abs() < 1e-15 { 0.0 } else { x }
}

/// Evaluate an arithmetic expression.
pub(crate) fn evaluate(expr: &str) -> Result<f64, String> {
    if expr.chars().count() > MAX_EXPR_CHARS {
        return Err(format!(
            "Expression too long ({} characters, the limit is {MAX_EXPR_CHARS})",
            expr.chars().count()
        ));
    }
    if expr.trim().is_empty() {
        return Err("Empty expression".into());
    }
    let mut p = Parser {
        toks: lex(expr)?,
        i: 0,
        depth: 0,
    };
    let v = p.expr()?;
    let t = p.peek().clone();
    if t.tok != Tok::End {
        return Err(syntax(
            t.pos,
            format!("unexpected {}", Parser::describe(&t.tok)),
        ));
    }
    Ok(v)
}

// ---------------------------------------------------------------------------------------------
// Tool: calculate
// ---------------------------------------------------------------------------------------------

/// Arithmetic calculator tool.
pub struct Calculate;

#[async_trait]
impl Tool for Calculate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "calculate".into(),
            description: "Evaluate an arithmetic expression exactly. Use it for ANY non-trivial \
                          arithmetic (totals, percentages, tips, splits, powers, roots) instead \
                          of computing in your head. Supports + - * / ^ % (remainder), \
                          parentheses, unary minus, decimals, scientific notation (1.5e3), \
                          thousands separators (1,234.5), constants pi and e, and the functions \
                          sqrt cbrt abs round floor ceil ln log (base 10) log2 exp sin cos tan \
                          asin acos atan (radians) min max. Write a percentage as a product: \
                          15% of 80 is 0.15*80. Returns the result ready to read aloud."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "expression": {"type": "string", "description": "e.g. (1250 + 480) * 1.08 / 3"}
                },
                "required": ["expression"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let expr = str_field(&input, "expression")?;
        evaluate(expr).map(format_number).map_err(AgentError::tool)
    }
}

// ---------------------------------------------------------------------------------------------
// Tool: convert_units
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dim {
    Length,
    Mass,
    Volume,
    Temperature,
    Speed,
    Area,
    Data,
    Time,
    Energy,
    Pressure,
}

impl Dim {
    fn name(self) -> &'static str {
        match self {
            Dim::Length => "length",
            Dim::Mass => "mass",
            Dim::Volume => "volume",
            Dim::Temperature => "temperature",
            Dim::Speed => "speed",
            Dim::Area => "area",
            Dim::Data => "data size",
            Dim::Time => "time",
            Dim::Energy => "energy",
            Dim::Pressure => "pressure",
        }
    }
}

struct UnitDef {
    dim: Dim,
    /// Display symbol.
    symbol: &'static str,
    /// Multiplier to the dimension's base unit (m, kg, L, m/s, m2, B, s, J, Pa). Unused for
    /// temperature, which is converted through kelvin.
    factor: f64,
    /// Normalized spellings: lowercase, no spaces, hyphens, dots or degree signs.
    aliases: &'static [&'static str],
}

const fn u(
    dim: Dim,
    symbol: &'static str,
    factor: f64,
    aliases: &'static [&'static str],
) -> UnitDef {
    UnitDef {
        dim,
        symbol,
        factor,
        aliases,
    }
}

use Dim::{Area, Data, Energy, Length, Mass, Pressure, Speed, Temperature, Time, Volume};

#[rustfmt::skip]
const UNITS: &[UnitDef] = &[
    // Length (base: metre)
    u(Length, "mm", 0.001, &["mm", "millimeter", "millimetre"]),
    u(Length, "cm", 0.01, &["cm", "centimeter", "centimetre"]),
    u(Length, "m", 1.0, &["m", "meter", "metre"]),
    u(Length, "km", 1000.0, &["km", "kilometer", "kilometre", "kms"]),
    u(Length, "in", 0.0254, &["in", "inch", "inches", "\""]),
    u(Length, "ft", 0.3048, &["ft", "foot", "feet", "'"]),
    u(Length, "yd", 0.9144, &["yd", "yard", "yds"]),
    u(Length, "mi", 1609.344, &["mi", "mile", "mls"]),
    u(Length, "nmi", 1852.0, &["nmi", "nauticalmile", "nm"]),
    // Mass (base: kilogram)
    u(Mass, "mg", 1e-6, &["mg", "milligram"]),
    u(Mass, "g", 0.001, &["g", "gram", "gramme", "grams", "gs"]),
    u(Mass, "kg", 1.0, &["kg", "kgs", "kilo", "kilogram", "kilogramme", "kilos"]),
    u(Mass, "t", 1000.0, &["t", "tonne", "metricton", "mt"]),
    u(Mass, "oz", 0.028349523125, &["oz", "ounce", "ozs"]),
    u(Mass, "lb", 0.45359237, &["lb", "lbs", "pound", "poundmass"]),
    u(Mass, "st", 6.35029318, &["st", "stone"]),
    // Volume (base: litre)
    u(Volume, "ml", 0.001, &["ml", "milliliter", "millilitre", "cc"]),
    u(Volume, "cl", 0.01, &["cl", "centiliter", "centilitre"]),
    u(Volume, "dl", 0.1, &["dl", "deciliter", "decilitre"]),
    u(Volume, "l", 1.0, &["l", "liter", "litre"]),
    u(Volume, "cup", 0.2365882365, &["cup", "uscup"]),
    u(Volume, "tbsp", 0.01478676478125, &["tbsp", "tablespoon", "tbs", "tbl"]),
    u(Volume, "tsp", 0.00492892159375, &["tsp", "teaspoon"]),
    u(Volume, "fl oz", 0.0295735295625, &["floz", "fluidounce", "usfluidounce"]),
    u(Volume, "gal", 3.785411784, &["gal", "gallon", "usgallon", "gals"]),
    u(Volume, "pt", 0.473176473, &["pt", "pint", "uspint", "pts"]),
    u(Volume, "qt", 0.946352946, &["qt", "quart", "usquart", "qts"]),
    u(Volume, "m3", 1000.0, &["m3", "cubicmeter", "cubicmetre", "cbm"]),
    // Speed (base: m/s)
    u(Speed, "m/s", 1.0, &["m/s", "mps", "meterpersecond", "metrepersecond", "meterspersecond", "metrespersecond"]),
    u(Speed, "km/h", 1.0 / 3.6, &["km/h", "kmh", "kph", "kmph", "kilometerperhour", "kilometreperhour", "kilometersperhour", "kilometresperhour"]),
    u(Speed, "mph", 0.44704, &["mph", "mileperhour", "milesperhour"]),
    u(Speed, "knot", 1852.0 / 3600.0, &["knot", "kn", "kt", "kts"]),
    u(Speed, "ft/s", 0.3048, &["ft/s", "fps", "footpersecond", "feetpersecond"]),
    // Area (base: m2)
    u(Area, "cm2", 1e-4, &["cm2", "squarecentimeter", "squarecentimetre", "sqcm"]),
    u(Area, "m2", 1.0, &["m2", "squaremeter", "squaremetre", "sqm"]),
    u(Area, "km2", 1e6, &["km2", "squarekilometer", "squarekilometre", "sqkm"]),
    u(Area, "in2", 0.00064516, &["in2", "squareinch", "squareinches", "sqin"]),
    u(Area, "ft2", 0.09290304, &["ft2", "squarefoot", "squarefeet", "sqft"]),
    u(Area, "yd2", 0.83612736, &["yd2", "squareyard", "sqyd"]),
    u(Area, "mi2", 2_589_988.110336, &["mi2", "squaremile", "sqmi"]),
    u(Area, "acre", 4046.8564224, &["acre", "ac"]),
    u(Area, "hectare", 10_000.0, &["hectare", "ha"]),
    // Data (base: byte)
    u(Data, "B", 1.0, &["b", "byte"]),
    u(Data, "KB", 1e3, &["kb", "kilobyte"]),
    u(Data, "MB", 1e6, &["mb", "megabyte"]),
    u(Data, "GB", 1e9, &["gb", "gigabyte"]),
    u(Data, "TB", 1e12, &["tb", "terabyte"]),
    u(Data, "KiB", 1024.0, &["kib", "kibibyte"]),
    u(Data, "MiB", 1_048_576.0, &["mib", "mebibyte"]),
    u(Data, "GiB", 1_073_741_824.0, &["gib", "gibibyte"]),
    u(Data, "TiB", 1_099_511_627_776.0, &["tib", "tebibyte"]),
    // Time (base: second; a year is 365.25 days)
    u(Time, "ms", 0.001, &["ms", "msec", "millisecond"]),
    u(Time, "s", 1.0, &["s", "sec", "second", "secs"]),
    u(Time, "min", 60.0, &["min", "minute", "mins"]),
    u(Time, "h", 3600.0, &["h", "hr", "hour", "hrs"]),
    u(Time, "day", 86_400.0, &["day", "d"]),
    u(Time, "week", 604_800.0, &["week", "wk", "wks"]),
    u(Time, "year", 31_557_600.0, &["year", "yr", "yrs", "y"]),
    // Energy (base: joule; cal is the small thermochemical calorie, food calories are kcal)
    u(Energy, "J", 1.0, &["j", "joule"]),
    u(Energy, "kJ", 1e3, &["kj", "kilojoule"]),
    u(Energy, "cal", 4.184, &["cal", "calorie", "smallcalorie", "gramcalorie"]),
    u(Energy, "kcal", 4184.0, &["kcal", "kilocalorie", "foodcalorie", "largecalorie"]),
    u(Energy, "Wh", 3600.0, &["wh", "watthour"]),
    u(Energy, "kWh", 3.6e6, &["kwh", "kilowatthour"]),
    // Pressure (base: pascal)
    u(Pressure, "Pa", 1.0, &["pa", "pascal"]),
    u(Pressure, "kPa", 1e3, &["kpa", "kilopascal"]),
    u(Pressure, "bar", 1e5, &["bar"]),
    u(Pressure, "psi", 6894.757293168, &["psi", "poundpersquareinch", "poundspersquareinch"]),
    u(Pressure, "atm", 101_325.0, &["atm", "atmosphere", "standardatmosphere"]),
    // Temperature (converted through kelvin)
    u(Temperature, "\u{b0}C", 1.0, &["c", "celsius", "centigrade"]),
    u(Temperature, "\u{b0}F", 1.0, &["f", "fahrenheit"]),
    u(Temperature, "K", 1.0, &["k", "kelvin"]),
];

/// Lowercase and drop spaces, hyphens, dots, underscores, degree signs and carets; superscript
/// digits become plain digits ("m²" -> "m2").
fn normalize_unit(s: &str) -> String {
    s.trim()
        .chars()
        .filter_map(|c| match c {
            '\u{b0}' | '\u{ba}' | '^' | '.' | '-' | '_' | '\u{2009}' | '\u{a0}' => None,
            '\u{b2}' => Some('2'),
            '\u{b3}' => Some('3'),
            c if c.is_whitespace() => None,
            c => Some(c.to_ascii_lowercase()),
        })
        .collect::<String>()
        .replace("\u{2019}", "'")
}

fn find_unit(name: &str) -> Option<&'static UnitDef> {
    let key = normalize_unit(name);
    let by_alias = |k: &str| UNITS.iter().find(|u| u.aliases.contains(&k));
    if let Some(u) = by_alias(&key) {
        return Some(u);
    }
    // "degrees celsius", "degree fahrenheit", "deg C"
    for prefix in ["degrees", "degree", "deg"] {
        if let Some(rest) = key.strip_prefix(prefix)
            && let Some(u) = by_alias(rest).filter(|u| u.dim == Dim::Temperature)
        {
            return Some(u);
        }
    }
    // Plurals: "miles", "gallons", "kilometers", "pounds sterling" is not a unit.
    if key.len() >= 4 {
        for suffix in ["es", "s"] {
            if let Some(stem) = key.strip_suffix(suffix)
                && let Some(u) = by_alias(stem)
            {
                return Some(u);
            }
        }
    }
    None
}

/// Convert through the base unit (kelvin for temperature).
fn convert(value: f64, from: &UnitDef, to: &UnitDef) -> Result<f64, String> {
    if from.dim == Dim::Temperature {
        let kelvin = match from.symbol {
            "\u{b0}C" => value + 273.15,
            "\u{b0}F" => (value - 32.0) * 5.0 / 9.0 + 273.15,
            _ => value,
        };
        if kelvin < -1e-9 {
            return Err("That temperature is below absolute zero".into());
        }
        return Ok(match to.symbol {
            "\u{b0}C" => kelvin - 273.15,
            "\u{b0}F" => (kelvin - 273.15) * 9.0 / 5.0 + 32.0,
            _ => kelvin,
        });
    }
    Ok(value * from.factor / to.factor)
}

/// Format a conversion result. Rounds away float noise from affine temperature maths
/// (100 C -> 212 F) before formatting.
fn convert_text(value: f64, from: &str, to: &str) -> Result<String, String> {
    let unknown = |n: &str| {
        format!(
            "Unknown unit `{n}`. Supported: length (mm cm m km in ft yd mi nmi), mass (mg g kg t \
             oz lb st), volume (ml l cup tbsp tsp floz gal pt qt m3), temperature (C F K), speed \
             (m/s km/h mph knots), area (m2 km2 ft2 acre hectare), data (B KB MB GB TB KiB MiB \
             GiB TiB), time (s min h day week year), energy (J kJ cal kcal Wh kWh), pressure (Pa \
             kPa bar psi atm)"
        )
    };
    let f = find_unit(from).ok_or_else(|| unknown(from))?;
    let t = find_unit(to).ok_or_else(|| unknown(to))?;
    if f.dim != t.dim {
        return Err(format!(
            "Cannot convert {} ({}) to {} ({}): different kinds of quantity",
            f.dim.name(),
            f.symbol,
            t.dim.name(),
            t.symbol
        ));
    }
    let result = convert(value, f, t)?;
    if !result.is_finite() {
        return Err("The result is too large".into());
    }
    // Remove representation noise such as 211.99999999999997.
    let result = format!("{result:.12e}").parse::<f64>().unwrap_or(result);
    Ok(format!(
        "{} {} = {} {}",
        format_number(value),
        label(f, value),
        format_number(result),
        label(t, result)
    ))
}

/// Unit label for display; spelled-out units take an "s" unless the amount is exactly 1.
fn label(unit: &UnitDef, amount: f64) -> String {
    const WORDS: &[&str] = &["cup", "knot", "acre", "hectare", "day", "week", "year"];
    if WORDS.contains(&unit.symbol) && amount != 1.0 {
        format!("{}s", unit.symbol)
    } else {
        unit.symbol.to_owned()
    }
}

/// Unit conversion tool.
pub struct ConvertUnits;

#[async_trait]
impl Tool for ConvertUnits {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "convert_units".into(),
            description: "Convert a value between units instead of converting in your head. \
                          Kinds: length (mm cm m km in ft yd mi nmi), mass (mg g kg t oz lb st), \
                          volume (ml l cup tbsp tsp floz gal pt qt m3; US measures), temperature \
                          (C F K), speed (m/s km/h mph knots), area (m2 km2 ft2 acre hectare), \
                          data (B KB MB GB TB, KiB MiB GiB TiB), time (s min h day week year), \
                          energy (J kJ cal kcal Wh kWh; food calories are kcal), pressure (Pa \
                          kPa bar psi atm). Names and plurals work (\"kilometers\", \"Celsius\", \
                          \"pounds\"). Both units must be the same kind. For money use \
                          exchange_rate."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "value": {"type": "number", "description": "The amount to convert."},
                    "from": {"type": "string", "description": "Unit to convert from, e.g. \"km\"."},
                    "to": {"type": "string", "description": "Unit to convert to, e.g. \"mi\"."}
                },
                "required": ["value", "from", "to"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let value = match input.get("value") {
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|v| v.is_finite())
                .ok_or_else(|| AgentError::tool("`value` is not a finite number"))?,
            Some(Value::String(s)) => evaluate(s).map_err(AgentError::tool)?,
            _ => return Err(AgentError::tool("missing required number argument `value`")),
        };
        let from = str_field(&input, "from")?;
        let to = str_field(&input, "to")?;
        convert_text(value, from, to).map_err(AgentError::tool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calc(e: &str) -> String {
        evaluate(e).map_or_else(|err| format!("ERR {err}"), format_number)
    }

    #[test]
    fn basic_arithmetic_and_precedence() {
        assert_eq!(calc("1+2*3"), "7");
        assert_eq!(calc("(1+2)*3"), "9");
        assert_eq!(calc("10/4"), "2.5");
        assert_eq!(calc("10 % 4"), "2");
        assert_eq!(calc("-5 + 2"), "-3");
        assert_eq!(calc("2 - -2"), "4");
        assert_eq!(calc("1 - 2 - 3"), "-4");
        assert_eq!(calc("100 / 10 / 5"), "2");
        assert_eq!(calc("3 \u{d7} 4 \u{f7} 2 \u{2212} 1"), "5");
    }

    #[test]
    fn power_is_right_associative_and_binds_tighter_than_unary_minus() {
        assert_eq!(calc("2^3^2"), "512");
        assert_eq!(calc("-2^2"), "-4");
        assert_eq!(calc("2^-1"), "0.5");
        assert_eq!(calc("2**10"), "1,024");
        assert_eq!(calc("(-2)^2"), "4");
        assert_eq!(calc("2^0.5"), "1.414213562");
    }

    #[test]
    fn floating_point_noise_is_hidden() {
        assert_eq!(calc("0.1+0.2"), "0.3");
        assert_eq!(calc("0.3-0.1-0.2"), "0");
        assert_eq!(calc("1/3"), "0.3333333333");
        assert_eq!(calc("0.15*80"), "12");
        assert_eq!(calc("sin(pi)"), "0");
        assert_eq!(calc("cos(pi/2)"), "0");
    }

    #[test]
    fn number_literals() {
        assert_eq!(calc("1_000_000 + 1"), "1,000,001");
        assert_eq!(calc("1,234,567 + 1"), "1,234,568");
        assert_eq!(calc("1,234.5 * 2"), "2,469");
        assert_eq!(calc("1.5e3"), "1,500");
        assert_eq!(calc("2E-2"), "0.02");
        assert_eq!(calc("1e+2"), "100");
        assert_eq!(calc(".5 + .25"), "0.75");
        assert_eq!(calc("5. + 1"), "6");
        assert_eq!(calc("12345.678"), "12,345.678");
    }

    #[test]
    fn comma_is_thousands_only_before_exactly_three_digits() {
        assert_eq!(calc("max(1, 2)"), "2");
        assert_eq!(calc("max(1,2,3)"), "3");
        assert_eq!(calc("max(10,2000)"), "2,000");
        assert_eq!(calc("max(1,2345)"), "2,345");
        assert_eq!(calc("1,234"), "1,234");
        // four digits before the comma: a separator between arguments, not thousands
        assert_eq!(calc("max(1234,567)"), "1,234");
    }

    #[test]
    fn constants_and_functions() {
        assert_eq!(calc("pi"), "3.141592654");
        assert_eq!(calc("PI * 2"), "6.283185307");
        assert_eq!(calc("e"), "2.718281828");
        assert_eq!(calc("sqrt(144)"), "12");
        assert_eq!(calc("sqrt(2)"), "1.414213562");
        assert_eq!(calc("cbrt(27)"), "3");
        assert_eq!(calc("cbrt(-8)"), "-2");
        assert_eq!(calc("abs(-3.5)"), "3.5");
        assert_eq!(calc("round(2.5)"), "3");
        assert_eq!(calc("round(-2.5)"), "-3");
        assert_eq!(calc("round(3.14159, 2)"), "3.14");
        assert_eq!(calc("floor(-1.5)"), "-2");
        assert_eq!(calc("ceil(1.2)"), "2");
        assert_eq!(calc("ln(e)"), "1");
        assert_eq!(calc("log(1000)"), "3");
        assert_eq!(calc("log2(1024)"), "10");
        assert_eq!(calc("exp(0)"), "1");
        assert_eq!(calc("sin(pi/6)"), "0.5");
        assert_eq!(calc("tan(pi/4)"), "1");
        assert_eq!(calc("asin(1)"), "1.570796327");
        assert_eq!(calc("acos(1)"), "0");
        assert_eq!(calc("atan(1)*4"), "3.141592654");
        assert_eq!(calc("min(3, 1, 2)"), "1");
        assert_eq!(calc("max(3)"), "3");
        assert_eq!(calc("MAX(1, 5) + Sqrt(4)"), "7");
    }

    #[test]
    fn formatting_for_speech() {
        assert_eq!(format_number(0.0), "0");
        assert_eq!(format_number(-0.0), "0");
        assert_eq!(format_number(1234.0), "1,234");
        assert_eq!(format_number(-1234567.0), "-1,234,567");
        assert_eq!(format_number(1099511627776.0), "1,099,511,627,776");
        assert_eq!(format_number(12345.678), "12,345.678");
        assert_eq!(format_number(0.00001234), "0.00001234");
        assert_eq!(format_number(1.5e-9), "1.5e-9");
        assert_eq!(format_number(2f64.powi(64)), "18,446,744,070,000,000,000");
        assert_eq!(format_number(1e25), "1e25");
        assert_eq!(format_number(123456.7890123456), "123,456.789");
        assert_eq!(format_number(f64::NAN), "undefined");
        assert_eq!(format_sig(0.123456, 3), "0.123");
        assert_eq!(format_sig(2540000.456, 9), "2,540,000.46");
    }

    #[test]
    fn errors_have_positions() {
        assert!(calc("1/0").contains("division by zero"));
        assert!(calc("1/0").contains("position 2"));
        assert!(calc("5 % 0").contains("modulo by zero"));
        assert!(calc("0^-1").contains("division by zero"));
        assert!(calc("foo + 1").contains("Unknown name `foo` at position 1"));
        assert!(calc("1 + bar(2)").contains("Unknown function `bar` at position 5"));
        assert!(calc("(1 + 2").contains("position 7"));
        assert!(calc("(1 + 2").contains("expected `)`"));
        assert!(calc("1 +").contains("Syntax error at position 4"));
        assert!(calc("1 2").contains("unexpected a number"));
        assert!(calc("1 2").contains("position 3"));
        assert!(calc("3 $ 4").contains("unexpected character `$`"));
        assert!(calc("2 3 +").starts_with("ERR Syntax error at position 3"));
        assert!(calc("sqrt 4").contains("expected `(` after function `sqrt`"));
        assert!(calc("sqrt(1, 2)").contains("takes 1 argument"));
        assert!(calc("round(1,2,3)").contains("1 to 2 arguments"));
        assert!(calc("min()").contains("at least 1"));
        assert!(calc("sqrt(-1)").contains("non-negative"));
        assert!(calc("ln(0)").contains("positive"));
        assert!(calc("asin(2)").contains("between -1 and 1"));
        assert!(calc("(-8)^0.5").contains("not a real number"));
        assert!(calc("10^400").contains("too large"));
        assert!(calc("1e999").contains("too large"));
        assert!(calc("").contains("Empty"));
        assert!(calc("   ").contains("Empty"));
        assert!(calc(".").contains("unexpected character"));
        assert!(calc("2 ^").contains("Syntax error"));
        assert!(calc(")").contains("Syntax error at position 1"));
    }

    #[test]
    fn length_and_depth_limits() {
        let long = format!("1{}", "+1".repeat(300));
        assert!(calc(&long).contains("too long"));
        let nested = format!("{}1{}", "(".repeat(200), ")".repeat(200));
        assert!(calc(&nested).contains("nested too deeply"));
        let unary = format!("{}1", "-".repeat(400));
        assert!(calc(&unary).contains("too long") || calc(&unary).contains("too deeply"));
        let unary = format!("{}1", "-".repeat(300));
        assert!(calc(&unary).contains("nested too deeply"));
        let pow = format!("1{}", "^2".repeat(200));
        assert!(calc(&pow).contains("nested too deeply"));
        // moderately nested input is fine
        let ok = format!("{}1{}", "(".repeat(50), ")".repeat(50));
        assert_eq!(calc(&ok), "1");
    }

    fn conv(v: f64, from: &str, to: &str) -> String {
        convert_text(v, from, to).unwrap_or_else(|e| format!("ERR {e}"))
    }

    #[test]
    fn converts_length_mass_volume() {
        assert_eq!(conv(100.0, "km", "mi"), "100 km = 62.13711922 mi");
        assert_eq!(conv(1.0, "mile", "km"), "1 mi = 1.609344 km");
        assert_eq!(conv(6.0, "feet", "cm"), "6 ft = 182.88 cm");
        assert_eq!(conv(12.0, "inches", "ft"), "12 in = 1 ft");
        assert_eq!(conv(1.0, "nautical miles", "km"), "1 nmi = 1.852 km");
        assert_eq!(conv(150.0, "pounds", "kg"), "150 lb = 68.0388555 kg");
        assert_eq!(conv(1.0, "kilogram", "lbs"), "1 kg = 2.204622622 lb");
        assert_eq!(conv(16.0, "oz", "lb"), "16 oz = 1 lb");
        assert_eq!(conv(1.0, "stone", "lb"), "1 st = 14 lb");
        assert_eq!(conv(2.0, "tonnes", "kg"), "2 t = 2,000 kg");
        assert_eq!(conv(1.0, "gallon", "liters"), "1 gal = 3.785411784 l");
        assert_eq!(conv(3.0, "tsp", "tbsp"), "3 tsp = 1 tbsp");
        assert_eq!(conv(2.0, "cups", "ml"), "2 cups = 473.176473 ml");
        assert_eq!(conv(1.0, "m3", "l"), "1 m3 = 1,000 l");
        assert_eq!(conv(1.0, "quart", "pints"), "1 qt = 2 pt");
        assert_eq!(conv(1.0, "fl oz", "ml"), "1 fl oz = 29.57352956 ml");
    }

    #[test]
    fn converts_temperature_affinely() {
        assert_eq!(conv(100.0, "C", "F"), "100 \u{b0}C = 212 \u{b0}F");
        assert_eq!(conv(32.0, "\u{b0}F", "\u{b0}C"), "32 \u{b0}F = 0 \u{b0}C");
        assert_eq!(conv(0.0, "Celsius", "K"), "0 \u{b0}C = 273.15 K");
        assert_eq!(
            conv(98.6, "fahrenheit", "celsius"),
            "98.6 \u{b0}F = 37 \u{b0}C"
        );
        assert_eq!(
            conv(-40.0, "degrees C", "degrees F"),
            "-40 \u{b0}C = -40 \u{b0}F"
        );
        assert_eq!(conv(300.0, "kelvin", "c"), "300 K = 26.85 \u{b0}C");
        assert_eq!(conv(20.0, "\u{b0}C", "\u{b0}C"), "20 \u{b0}C = 20 \u{b0}C");
        assert!(conv(-300.0, "C", "F").contains("absolute zero"));
    }

    #[test]
    fn converts_speed_area_data_time_energy_pressure() {
        assert_eq!(conv(100.0, "km/h", "mph"), "100 km/h = 62.13711922 mph");
        assert_eq!(conv(10.0, "m/s", "km/h"), "10 m/s = 36 km/h");
        assert_eq!(conv(60.0, "mph", "knots"), "60 mph = 52.13857451 knots");
        assert_eq!(conv(1.0, "hectare", "m2"), "1 hectare = 10,000 m2");
        assert_eq!(conv(1.0, "acre", "ft2"), "1 acre = 43,560 ft2");
        assert_eq!(
            conv(1.0, "square kilometer", "hectares"),
            "1 km2 = 100 hectares"
        );
        assert_eq!(conv(1.0, "GB", "MB"), "1 GB = 1,000 MB");
        assert_eq!(conv(1.0, "GiB", "MiB"), "1 GiB = 1,024 MiB");
        assert_eq!(conv(1.0, "TB", "GiB"), "1 TB = 931.3225746 GiB");
        assert_eq!(conv(1.5, "hours", "min"), "1.5 h = 90 min");
        assert_eq!(conv(2.0, "weeks", "days"), "2 weeks = 14 days");
        assert_eq!(conv(1.0, "year", "days"), "1 year = 365.25 days");
        assert_eq!(conv(1.0, "kWh", "kJ"), "1 kWh = 3,600 kJ");
        assert_eq!(conv(1.0, "kcal", "cal"), "1 kcal = 1,000 cal");
        assert_eq!(conv(1.0, "atm", "kPa"), "1 atm = 101.325 kPa");
        assert_eq!(conv(1.0, "bar", "psi"), "1 bar = 14.50377377 psi");
    }

    #[test]
    fn spelling_variants() {
        for (a, b) in [
            ("KILOMETERS", "km"),
            ("Kilometres", "km"),
            ("meters", "m"),
            ("sq ft", "ft2"),
            ("square feet", "ft2"),
            ("m\u{b2}", "m2"),
            ("kilometers per hour", "km/h"),
            ("miles per hour", "mph"),
            ("Kg", "kilograms"),
        ] {
            assert_eq!(
                find_unit(a).map(|u| u.symbol),
                find_unit(b).map(|u| u.symbol),
                "{a} vs {b}"
            );
            assert!(find_unit(a).is_some(), "{a}");
        }
    }

    #[test]
    fn refuses_cross_dimension_and_unknown_units() {
        let e = conv(1.0, "km", "kg");
        assert!(e.contains("Cannot convert length (km) to mass (kg)"), "{e}");
        assert!(conv(1.0, "C", "m").contains("temperature"));
        assert!(conv(1.0, "m2", "m3").contains("area"));
        let e = conv(1.0, "parsec", "km");
        assert!(e.contains("Unknown unit `parsec`"), "{e}");
        assert!(conv(1.0, "km", "zzz").contains("Unknown unit `zzz`"));
    }

    #[tokio::test]
    async fn tools_work_end_to_end_without_context_use() {
        // The tools ignore the context, but `call` needs one; build a minimal one.
        let ctx = ToolContext {
            workspace: std::env::temp_dir(),
            http: reqwest::Client::new(),
            config: std::sync::Arc::new(emily_core::Config::default()),
            cancel: tokio_util::sync::CancellationToken::new(),
            recent_history: std::sync::Arc::new(Vec::new()),
            user_text: "".into(),
            user_turn: 0,
            stt_confidence: None,
            progress: None,
            confirm: None,
            taint: Default::default(),
            prior_taint: Default::default(),
        };
        let r = Calculate
            .call(json!({"expression": "0.15 * 80"}), &ctx)
            .await
            .unwrap();
        assert_eq!(r, "12");
        assert!(Calculate.call(json!({}), &ctx).await.is_err());
        assert!(
            Calculate
                .call(json!({"expression": "1/0"}), &ctx)
                .await
                .is_err()
        );
        let r = ConvertUnits
            .call(json!({"value": 100, "from": "km", "to": "mi"}), &ctx)
            .await
            .unwrap();
        assert_eq!(r, "100 km = 62.13711922 mi");
        let r = ConvertUnits
            .call(json!({"value": "1,000", "from": "g", "to": "kg"}), &ctx)
            .await
            .unwrap();
        assert_eq!(r, "1,000 g = 1 kg");
        assert!(
            ConvertUnits
                .call(json!({"from": "g", "to": "kg"}), &ctx)
                .await
                .is_err()
        );
        assert!(!Calculate.untrusted() && !Calculate.sensitive());
        assert!(!ConvertUnits.untrusted() && !ConvertUnits.sensitive());
        assert!(Calculate.spoken_hint(&json!({})).is_none());
        assert_eq!(Calculate.spec().name, "calculate");
        assert_eq!(ConvertUnits.spec().name, "convert_units");
    }
}
