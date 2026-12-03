//! The kana table: every hiragana and katakana with its romaji and the row it is taught in.
//!
//! It is the kana drill's alphabet, a small JSON file embedded in the binary (`content/kana.json`),
//! parsed once the first time anything asks for it ([`table`]).

use std::sync::OnceLock;

use serde::Deserialize;

/// The table as shipped.
const KANA_JSON: &str = include_str!("../../content/kana.json");

/// One kana character.
#[derive(Debug, Clone, Deserialize)]
pub struct Kana {
    /// The character.
    pub char: String,
    /// Its romaji.
    pub romaji: String,
    /// `hiragana` or `katakana`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The row it is taught in (`vowels`, `k`, `dakuten`, ...).
    pub row: String,
}

/// All kana, in teaching order.
#[derive(Debug, Default)]
pub struct Table {
    kana: Vec<Kana>,
}

/// The embedded table, parsed on first use. A broken file (a build error caught by the tests)
/// gives an empty table rather than a failure at run time.
pub fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| Table::parse(KANA_JSON).unwrap_or_default())
}

/// The words a learner practises the long-vowel mark `ー` with: katakana-only items, taught after
/// the katakana `n-solo` row (the mark is not a kana of its own, so the pack has no entry).
const LONG_MARKS: [(&str, &str); 3] = [("カー", "kaa"), ("ミー", "mii"), ("ルー", "ruu")];

/// `kana` with the long-mark items placed after the katakana `n-solo` row (at the end when the
/// pack has no such row).
fn with_long_marks(mut kana: Vec<Kana>) -> Vec<Kana> {
    let at = kana
        .iter()
        .rposition(|k| k.kind == "katakana" && k.row == "n-solo")
        .map_or(kana.len(), |i| i + 1);
    let marks = LONG_MARKS.iter().map(|(char, romaji)| Kana {
        char: (*char).to_owned(),
        romaji: (*romaji).to_owned(),
        kind: "katakana".to_owned(),
        row: "long".to_owned(),
    });
    kana.splice(at..at, marks);
    kana
}

impl Table {
    /// Parse a table from its JSON (a list of kana).
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        Ok(Self {
            kana: with_long_marks(serde_json::from_str(json)?),
        })
    }

    /// Hiragana, in teaching order.
    pub fn hiragana(&self) -> impl Iterator<Item = &Kana> {
        self.kana.iter().filter(|k| k.kind == "hiragana")
    }

    /// Katakana, in teaching order.
    pub fn katakana(&self) -> impl Iterator<Item = &Kana> {
        self.kana.iter().filter(|k| k.kind == "katakana")
    }

    /// All kana in teaching order: hiragana first, then katakana.
    pub fn kana(&self) -> impl Iterator<Item = &Kana> {
        self.hiragana().chain(self.katakana())
    }

    /// Whether `text` is exactly one kana (or long-mark drill item) of the table, in either script.
    pub fn is_kana(&self, text: &str) -> bool {
        self.kana().any(|k| k.char == text)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn the_embedded_table_parses_and_is_complete() {
        let table = table();
        assert!(table.hiragana().count() >= 71);
        assert!(table.katakana().count() >= 71 + LONG_MARKS.len());
    }

    #[test]
    fn kana_come_hiragana_first_and_the_long_mark_items_follow_n() {
        let table = table();
        let all: Vec<&Kana> = table.kana().collect();
        let first_kata = all.iter().position(|k| k.kind == "katakana").unwrap();
        assert!(all[..first_kata].iter().all(|k| k.kind == "hiragana"));
        assert!(all[first_kata..].iter().all(|k| k.kind == "katakana"));
        assert!(table.is_kana("ア") && table.is_kana("あ") && table.is_kana("カー"));
        assert!(!table.is_kana("ー") && !table.is_kana("a"));
        // No katakana shares a character with a hiragana: progress keys cannot collide.
        let mut seen = HashSet::new();
        assert!(all.iter().all(|k| seen.insert(k.char.as_str())));
        let long: Vec<&str> = table
            .katakana()
            .skip_while(|k| k.row != "n-solo")
            .skip(1)
            .take(3)
            .map(|k| k.char.as_str())
            .collect();
        assert_eq!(long, ["カー", "ミー", "ルー"]);
    }
}
