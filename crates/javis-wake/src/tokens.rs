//! The model's BPE vocabulary (`tokens.txt`) and sentencepiece-style word segmentation.
//!
//! sherpa-onnx's keyword spotter does not tokenize text: every keyword line must already be a
//! sequence of tokens that exist in `tokens.txt`. This module reproduces the part of
//! sentencepiece we need. Each word is prefixed with the word-start marker `▁`, then split
//! into vocabulary pieces by greedy longest match.

use std::collections::HashMap;
use std::path::Path;

use crate::error::WakeError;

/// Sentencepiece word-start marker.
pub const WORD_START: char = '▁';

/// Upper bound on search nodes when enumerating alternative segmentations of one word.
const SEARCH_BUDGET: usize = 20_000;

/// The model vocabulary: token string to id.
#[derive(Debug, Clone)]
pub struct TokenTable {
    ids: HashMap<String, u32>,
    max_chars: usize,
    uppercase: bool,
}

impl TokenTable {
    /// Parse the contents of a `tokens.txt` (`<token> <id>` per line; blank lines ignored).
    pub fn parse(text: &str) -> Result<Self, WakeError> {
        let mut ids = HashMap::new();
        for (n, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            // The token itself never contains whitespace, so the id is after the last space.
            let (tok, id) = line.trim_end().rsplit_once(' ').ok_or_else(|| {
                WakeError::Bundle(format!(
                    "tokens.txt line {}: expected `<token> <id>`",
                    n + 1
                ))
            })?;
            let id: u32 = id.parse().map_err(|_| {
                WakeError::Bundle(format!("tokens.txt line {}: bad token id `{id}`", n + 1))
            })?;
            ids.insert(tok.to_owned(), id);
        }
        if ids.is_empty() {
            return Err(WakeError::Bundle("tokens.txt is empty".into()));
        }
        let max_chars = ids
            .keys()
            .filter(|t| is_text_token(t))
            .map(|t| t.chars().count())
            .max()
            .unwrap_or(1);
        let (mut upper, mut lower) = (0usize, 0usize);
        for t in ids.keys().filter(|t| is_text_token(t)) {
            if t.chars().any(char::is_uppercase) {
                upper += 1;
            }
            if t.chars().any(char::is_lowercase) {
                lower += 1;
            }
        }
        Ok(Self {
            ids,
            max_chars,
            uppercase: upper >= lower,
        })
    }

    /// Read and parse a `tokens.txt`.
    pub fn load(path: &Path) -> Result<Self, WakeError> {
        let text = std::fs::read_to_string(path).map_err(WakeError::io(path))?;
        Self::parse(&text)
    }

    /// Does the vocabulary contain `token` (including its `▁` marker, if any)?
    pub fn contains(&self, token: &str) -> bool {
        self.ids.contains_key(token)
    }

    /// Id of `token`, if present.
    pub fn id(&self, token: &str) -> Option<u32> {
        self.ids.get(token).copied()
    }

    /// Number of tokens.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Is the table empty? (Never true for a parsed table.)
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// `true` if the vocabulary is written in upper case (as the GigaSpeech models are).
    /// Words must be converted to the vocabulary's case before segmentation.
    pub fn is_uppercase(&self) -> bool {
        self.uppercase
    }

    /// Convert `word` to the vocabulary's case.
    pub fn adapt_case(&self, word: &str) -> String {
        if self.uppercase {
            word.to_uppercase()
        } else {
            word.to_lowercase()
        }
    }

    /// Greedy longest-match segmentation of one word (already in the vocabulary's case, no
    /// spaces). The first piece carries the `▁` marker. `None` if some character cannot be
    /// spelled with the vocabulary.
    pub fn segment_word(&self, word: &str) -> Option<Vec<String>> {
        let chars = marked_chars(word)?;
        let mut pieces = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            let max_end = (i + self.max_chars).min(chars.len());
            let end = (i + 1..=max_end)
                .rev()
                .find(|&e| self.contains(&chars[i..e].iter().collect::<String>()))?;
            pieces.push(chars[i..end].iter().collect());
            i = end;
        }
        Some(pieces)
    }

    /// Up to `limit` distinct segmentations of `word`, best first: fewest pieces, then the
    /// most frequent pieces (BPE vocabularies list frequent pieces first, so lower ids win).
    /// Includes the greedy segmentation when it ranks within `limit`.
    pub fn segmentations(&self, word: &str, limit: usize) -> Vec<Vec<String>> {
        let Some(chars) = marked_chars(word) else {
            return Vec::new();
        };
        let mut found: Vec<Vec<String>> = Vec::new();
        let mut budget = SEARCH_BUDGET;
        self.enumerate(&chars, 0, &mut Vec::new(), &mut found, &mut budget);
        found.sort_by_key(|seg| {
            let id_sum: u64 = seg
                .iter()
                .map(|p| u64::from(self.id(p).unwrap_or(u32::MAX)))
                .sum();
            (seg.len(), id_sum)
        });
        found.truncate(limit);
        found
    }

    fn enumerate(
        &self,
        chars: &[char],
        start: usize,
        cur: &mut Vec<String>,
        out: &mut Vec<Vec<String>>,
        budget: &mut usize,
    ) {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        if start == chars.len() {
            out.push(cur.clone());
            return;
        }
        let max_end = (start + self.max_chars).min(chars.len());
        for end in (start + 1..=max_end).rev() {
            let piece: String = chars[start..end].iter().collect();
            if self.contains(&piece) {
                cur.push(piece);
                self.enumerate(chars, end, cur, out, budget);
                cur.pop();
            }
        }
    }
}

/// `▁` followed by the characters of `word`; `None` for an empty word.
fn marked_chars(word: &str) -> Option<Vec<char>> {
    if word.is_empty() {
        return None;
    }
    Some(std::iter::once(WORD_START).chain(word.chars()).collect())
}

/// Ordinary vocabulary entries (not `<blk>`, `<unk>`, `<sos/eos>`).
fn is_text_token(t: &str) -> bool {
    !(t.starts_with('<') && t.len() > 1)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A tiny vocabulary shaped like the GigaSpeech one.
    pub(crate) fn mini() -> TokenTable {
        let toks = [
            "<blk>",
            "<sos/eos>",
            "<unk>",
            "S",
            "▁A",
            "▁HE",
            "▁HI",
            "Y",
            "V",
            "VI",
            "IS",
            "IC",
            "R",
            "▁JA",
            "AR",
            "'",
            "▁",
            "J",
            "A",
            "E",
            "H",
            "I",
            "▁THE",
            "▁JAR",
            "▁ST",
            "OP",
            "▁HAY",
            "AS",
            "▁E",
            "M",
            "IL",
            "LY",
            "ME",
            "▁PA",
        ];
        let text: String = toks
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{t} {i}\n"))
            .collect();
        TokenTable::parse(&text).expect("mini table")
    }

    #[test]
    fn parses_and_detects_case() {
        let t = mini();
        assert!(t.is_uppercase());
        assert!(t.contains("▁HE"));
        assert_eq!(t.id("▁HE"), Some(5));
        assert!(!t.contains("<blk>x"));
        assert_eq!(t.adapt_case("Emily"), "EMILY");
        let lower = TokenTable::parse("<blk> 0\n▁he 1\ny 2\n").expect("lower");
        assert!(!lower.is_uppercase());
        assert_eq!(lower.adapt_case("HeY"), "hey");
    }

    #[test]
    fn rejects_malformed_tables() {
        assert!(TokenTable::parse("").is_err());
        assert!(TokenTable::parse("oops\n").is_err());
        assert!(TokenTable::parse("a b\n").is_err());
    }

    #[test]
    fn greedy_longest_match() {
        let t = mini();
        // ▁HE + Y; there is no ▁HEY piece.
        assert_eq!(t.segment_word("HEY").expect("hey"), ["▁HE", "Y"]);
        // Longest first: ▁JAR beats ▁JA + R.
        assert_eq!(
            t.segment_word("JARVIS").expect("jarvis"),
            ["▁JAR", "VI", "S"]
        );
        assert_eq!(t.segment_word("JAVIS").expect("javis"), ["▁JA", "VI", "S"]);
        // The pieces the shipped model's vocabulary splits "emily" into.
        assert_eq!(
            t.segment_word("EMILY").expect("emily"),
            ["▁E", "M", "IL", "Y"]
        );
        assert_eq!(t.segment_word("A").expect("a"), ["▁A"]);
    }

    #[test]
    fn unspellable_words_are_rejected() {
        let t = mini();
        assert!(t.segment_word("JAZZ").is_none());
        assert!(t.segment_word("").is_none());
        assert!(t.segmentations("ZZ", 3).is_empty());
    }

    #[test]
    fn alternatives_are_ranked_and_distinct() {
        let t = mini();
        let alts = t.segmentations("EMILY", 10);
        assert!(alts.len() >= 3, "{alts:?}");
        // Fewest pieces first.
        assert_eq!(alts[0].len(), 4, "{alts:?}");
        for w in alts.windows(2) {
            assert!(w[0].len() <= w[1].len());
        }
        let mut uniq = alts.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), alts.len());
        assert!(alts.iter().all(|a| a.concat() == "▁EMILY"));
        assert_eq!(t.segmentations("EMILY", 2).len(), 2);
    }
}
