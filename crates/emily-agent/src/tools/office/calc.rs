//! A tiny calculator for the formulas models write into spreadsheets, so that the value of a
//! formula can be stored next to it (a viewer that does not calculate then shows a number).
//!
//! It knows numbers, `+ - * /`, brackets, cells of the same sheet (`B2`) and `SUM`, `AVERAGE`,
//! `MIN`, `MAX`, `COUNT` over cells and ranges. Anything else, and anything it is not sure
//! about, gives `None`: a missing value is fine (Excel calculates it), a wrong one is not.
//!
//! What counts as what, following Excel:
//! - A cell used directly in arithmetic: empty is 0; text is an error (`None`); a date or a
//!   totals-row cell is not worked out here (`None`).
//! - A range: empty and text cells are skipped; a date or totals-row cell inside it gives `None`.
//! - A single cell given to a function: used only if it holds a number.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

/// Lookups one sheet may spend before every remaining formula is left unevaluated.
pub const LOOKUP_BUDGET: u64 = 5_000_000;

/// Rows an Excel sheet has.
const MAX_ROWS: u32 = 1_048_576;

/// Position of a cell, counted from 0, the header row being row 0.
pub type Pos = (u32, u16);

/// What is known about the cells of a sheet.
pub struct Grid<'a> {
    /// Numbers, and the values of formulas worked out so far.
    pub values: &'a HashMap<Pos, f64>,
    /// Formula cells without a value yet.
    pub pending: &'a HashSet<Pos>,
    /// Text cells and the header row.
    pub text: &'a HashSet<Pos>,
    /// Dates and the totals row: never used.
    pub hard: &'a HashSet<Pos>,
    /// Lookups left.
    pub budget: &'a Cell<u64>,
}

struct Parser<'a> {
    chars: Vec<char>,
    at: usize,
    grid: &'a Grid<'a>,
}

/// The value of `formula` (without the leading `=`), if it can be worked out for sure.
pub fn evaluate(formula: &str, grid: &Grid) -> Option<f64> {
    let mut p = Parser {
        chars: formula.chars().filter(|c| !c.is_whitespace()).collect(),
        at: 0,
        grid,
    };
    let v = p.sum()?;
    (p.at == p.chars.len() && v.is_finite()).then_some(v)
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        let hit = self.peek() == Some(c);
        self.at += usize::from(hit);
        hit
    }

    fn spend(&self, n: u64) -> Option<()> {
        let left = self.grid.budget.get().checked_sub(n)?;
        self.grid.budget.set(left);
        Some(())
    }

    fn sum(&mut self) -> Option<f64> {
        let mut v = self.product()?;
        loop {
            if self.eat('+') {
                v += self.product()?;
            } else if self.eat('-') {
                v -= self.product()?;
            } else {
                return Some(v);
            }
        }
    }

    fn product(&mut self) -> Option<f64> {
        let mut v = self.factor()?;
        loop {
            if self.eat('*') {
                v *= self.factor()?;
            } else if self.eat('/') {
                let d = self.factor()?;
                if d == 0.0 {
                    return None;
                }
                v /= d;
            } else {
                return Some(v);
            }
        }
    }

    fn factor(&mut self) -> Option<f64> {
        if self.eat('-') {
            return Some(-self.factor()?);
        }
        if self.eat('+') {
            return self.factor();
        }
        if self.eat('(') {
            let v = self.sum()?;
            return self.eat(')').then_some(v);
        }
        match self.peek()? {
            c if c.is_ascii_digit() || c == '.' => self.number(),
            c if c.is_ascii_alphabetic() || c == '$' => {
                let word = self.word();
                if self.eat('(') {
                    let values = self.arguments()?;
                    self.eat(')').then_some(())?;
                    function(&word.to_ascii_uppercase(), &values)
                } else {
                    self.direct(cell_ref(&word)?)
                }
            }
            _ => None,
        }
    }

    fn number(&mut self) -> Option<f64> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '.') {
            self.at += 1;
        }
        self.chars[start..self.at]
            .iter()
            .collect::<String>()
            .parse()
            .ok()
    }

    fn word(&mut self) -> String {
        let start = self.at;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '$' || c == '_')
        {
            self.at += 1;
        }
        self.chars[start..self.at].iter().collect()
    }

    /// A cell used in arithmetic.
    fn direct(&self, cell: Pos) -> Option<f64> {
        self.spend(1)?;
        let g = self.grid;
        if g.pending.contains(&cell) || g.text.contains(&cell) || g.hard.contains(&cell) {
            return None;
        }
        Some(g.values.get(&cell).copied().unwrap_or(0.0))
    }

    /// A cell given alone to a function: only a number counts.
    fn bare(&self, cell: Pos, out: &mut Vec<f64>) -> Option<()> {
        self.spend(1)?;
        let g = self.grid;
        if g.pending.contains(&cell) || g.hard.contains(&cell) {
            return None;
        }
        if let Some(v) = g.values.get(&cell) {
            out.push(*v);
        }
        Some(())
    }

    fn range(&self, a: Pos, b: Pos, out: &mut Vec<f64>) -> Option<()> {
        let (rows, cols) = (
            u64::from(a.0.abs_diff(b.0)) + 1,
            u64::from(a.1.abs_diff(b.1)) + 1,
        );
        self.spend(rows.checked_mul(cols)?)?;
        let g = self.grid;
        for r in a.0.min(b.0)..=a.0.max(b.0) {
            for c in a.1.min(b.1)..=a.1.max(b.1) {
                if g.pending.contains(&(r, c)) || g.hard.contains(&(r, c)) {
                    return None;
                }
                if let Some(v) = g.values.get(&(r, c)) {
                    out.push(*v);
                }
            }
        }
        Some(())
    }

    /// The numbers of a function's arguments, separated by commas.
    fn arguments(&mut self) -> Option<Vec<f64>> {
        let mut out = Vec::new();
        loop {
            let save = self.at;
            let mut done = false;
            if self
                .peek()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '$')
            {
                let first = self.word();
                if self.eat(':') {
                    let second = self.word();
                    self.range(cell_ref(&first)?, cell_ref(&second)?, &mut out)?;
                    done = true;
                } else if matches!(self.peek(), Some(',' | ')'))
                    && let Some(cell) = cell_ref(&first)
                {
                    self.bare(cell, &mut out)?;
                    done = true;
                }
            }
            if !done {
                self.at = save;
                out.push(self.sum()?);
            }
            if !self.eat(',') {
                return Some(out);
            }
        }
    }
}

fn function(name: &str, v: &[f64]) -> Option<f64> {
    let sum: f64 = v.iter().sum();
    match name {
        "SUM" => Some(sum),
        "AVERAGE" => (!v.is_empty()).then(|| sum / v.len() as f64),
        "MIN" => v.iter().copied().reduce(f64::min),
        "MAX" => v.iter().copied().reduce(f64::max),
        "COUNT" => Some(v.len() as f64),
        _ => None,
    }
}

/// `B12` or `$B$12` as (row, column), both counted from 0.
pub fn cell_ref(word: &str) -> Option<Pos> {
    let w = word.replace('$', "");
    let letters = w.chars().take_while(char::is_ascii_alphabetic).count();
    let (col, row) = w.split_at(letters);
    if col.is_empty() || col.len() > 3 || row.is_empty() || !row.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let c = col
        .to_ascii_uppercase()
        .bytes()
        .fold(0u32, |a, b| a * 26 + u32::from(b - b'A' + 1));
    let r: u32 = row.parse().ok()?;
    ((1..=MAX_ROWS).contains(&r) && (1..=16384).contains(&c)).then(|| (r - 1, (c - 1) as u16))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        values: HashMap<Pos, f64>,
        pending: HashSet<Pos>,
        text: HashSet<Pos>,
        hard: HashSet<Pos>,
        budget: Cell<u64>,
    }

    impl Fixture {
        fn new() -> Self {
            // Row 0 is the header. B2=2, C2=5, B3=4, B4 empty, B5 text, B6 date, B7 totals,
            // D2 waits for its formula.
            let mut values = HashMap::new();
            values.insert((1, 1), 2.0);
            values.insert((1, 2), 5.0);
            values.insert((2, 1), 4.0);
            Self {
                values,
                pending: HashSet::from([(1, 3)]),
                text: HashSet::from([(0, 0), (0, 1), (4, 1)]),
                hard: HashSet::from([(5, 1), (6, 1)]),
                budget: Cell::new(LOOKUP_BUDGET),
            }
        }

        fn eval(&self, f: &str) -> Option<f64> {
            let grid = Grid {
                values: &self.values,
                pending: &self.pending,
                text: &self.text,
                hard: &self.hard,
                budget: &self.budget,
            };
            evaluate(f, &grid)
        }
    }

    #[test]
    fn simple_arithmetic_and_functions() {
        let f = Fixture::new();
        assert_eq!(f.eval("B2*C2"), Some(10.0));
        assert_eq!(f.eval("(B2+C2)*2-1"), Some(13.0));
        assert_eq!(f.eval("SUM(B2:C3)"), Some(11.0));
        assert_eq!(f.eval("sum(B2, C2, 1)"), Some(8.0));
        assert_eq!(f.eval("AVERAGE(B2:B3)"), Some(3.0));
        assert_eq!(f.eval("MAX(B2:C3)"), Some(5.0));
        assert_eq!(f.eval("MIN(B2,C2)"), Some(2.0));
        assert_eq!(f.eval("COUNT(B2:B4)"), Some(2.0));
        assert_eq!(f.eval("-$B$2"), Some(-2.0));
        assert_eq!(f.eval("B2/0"), None);
    }

    #[test]
    fn a_cell_that_is_not_a_number_is_never_counted_as_zero() {
        let f = Fixture::new();
        // Direct use: text, header, date and totals cells give nothing.
        assert_eq!(f.eval("B5+1"), None);
        assert_eq!(f.eval("A1*2"), None);
        assert_eq!(f.eval("B6+1"), None);
        assert_eq!(f.eval("B7+1"), None);
        // An empty cell is 0 in arithmetic, as in Excel.
        assert_eq!(f.eval("B4+1"), Some(1.0));
        // Waiting formulas give nothing.
        assert_eq!(f.eval("D2+1"), None);
        assert_eq!(f.eval("SUM(D2:D3)"), None);
    }

    #[test]
    fn single_cells_in_functions_count_only_when_they_hold_a_number() {
        let f = Fixture::new();
        // AVERAGE over (B2, empty B4) is the average of one number, not of two.
        assert_eq!(f.eval("AVERAGE(B2,B4)"), Some(2.0));
        assert_eq!(f.eval("AVERAGE(B4)"), None);
        assert_eq!(f.eval("COUNT(B2,B4,B5)"), Some(1.0));
        assert_eq!(f.eval("MIN(B2,B4)"), Some(2.0));
        assert_eq!(f.eval("MAX(B4,B5)"), None);
        assert_eq!(f.eval("SUM(B5)"), Some(0.0));
    }

    #[test]
    fn ranges_skip_text_but_stop_at_dates_and_totals() {
        let f = Fixture::new();
        assert_eq!(f.eval("SUM(B1:B5)"), Some(6.0));
        assert_eq!(f.eval("SUM(B2:B6)"), None);
        assert_eq!(f.eval("SUM(B2:B7)"), None);
        assert_eq!(f.eval("SUM(B6)"), None);
        assert_eq!(f.eval("AVERAGE(B2:B7)"), None);
    }

    #[test]
    fn anything_else_is_left_alone() {
        let f = Fixture::new();
        for formula in [
            "VLOOKUP(1,B2:C3,2)",
            "Other!A1",
            "S1!A1",
            "B2%",
            "IF(B2>1,1,0)",
            "B2 B3x",
            "SUM(",
            "A1A1",
            "XFE1+1",
            "A1048577+1",
        ] {
            assert_eq!(f.eval(formula), None, "{formula}");
        }
        assert_eq!(cell_ref("AB7"), Some((6, 27)));
        assert_eq!(cell_ref("7"), None);
        assert_eq!(cell_ref("A0"), None);
        assert_eq!(cell_ref("A1048576"), Some((1_048_575, 0)));
    }

    #[test]
    fn a_huge_range_runs_out_of_budget_instead_of_running_for_ever() {
        let f = Fixture::new();
        assert_eq!(f.eval("SUM(A1:XFD1048576)"), None);
        let g = Fixture::new();
        g.budget.set(3);
        assert_eq!(g.eval("B2+C2"), Some(7.0));
        assert_eq!(g.eval("B2+C2"), None);
    }
}
