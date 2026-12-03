//! The content pack: vocabulary, grammar and kana from Nihongo Path, embedded in the binary.
//!
//! The pack is a JSON file (`content/pack.json`, built by `content/build_pack.py`). It is parsed
//! once, the first time anything asks for it ([`pack`]), never at start-up.

use std::collections::HashSet;
use std::sync::OnceLock;

use serde::Deserialize;

/// The pack as shipped.
const PACK_JSON: &str = include_str!("../content/pack.json");

/// One vocabulary entry. Optional pack fields that the tutor does not use are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Vocab {
    /// The word as written (may contain kanji).
    pub word: String,
    /// Its reading in hiragana.
    pub reading: String,
    /// Its reading in romaji.
    #[serde(default)]
    pub romaji: String,
    /// English meaning.
    pub meaning: String,
    /// `N5` or `N4`.
    pub level: String,
    /// Lesson number inside the level.
    #[serde(default)]
    pub lesson: u32,
    /// Order inside the lesson.
    #[serde(default)]
    pub order: u32,
    /// Part of speech (`noun`, `verb`, `expression`, ...).
    #[serde(default)]
    pub pos: String,
    /// An example sentence in Japanese.
    #[serde(default)]
    pub example_jp: Option<String>,
}

/// One grammar point.
#[derive(Debug, Clone, Deserialize)]
pub struct Grammar {
    /// Title, with the English name.
    pub title: String,
    /// The pattern, such as `Verb (te-form) + から`.
    #[serde(default)]
    pub structure: String,
    /// What it means.
    #[serde(default)]
    pub meaning: String,
}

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

/// What a lookup found.
#[derive(Debug, Clone, Copy)]
pub enum Hit<'a> {
    /// A vocabulary entry.
    Vocab(&'a Vocab),
    /// A grammar point.
    Grammar(&'a Grammar),
}

#[derive(Deserialize)]
struct Raw {
    vocab: Vec<Vocab>,
    #[serde(default)]
    grammar: Vec<Grammar>,
    #[serde(default)]
    kana: Vec<Kana>,
}

/// The parsed pack.
#[derive(Debug, Default)]
pub struct Pack {
    vocab: Vec<Vocab>,
    grammar: Vec<Grammar>,
    kana: Vec<Kana>,
    /// Indexes into `vocab` in teaching order (N5 before N4, then lesson, then order), the first
    /// entry of each word only.
    path: Vec<usize>,
}

/// The embedded pack, parsed on first use. A broken pack (a build error caught by the tests)
/// gives an empty one rather than a failure at run time.
pub fn pack() -> &'static Pack {
    static PACK: OnceLock<Pack> = OnceLock::new();
    PACK.get_or_init(|| Pack::parse(PACK_JSON).unwrap_or_default())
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

/// `N5` first, then `N4`; anything else last.
fn level_rank(level: &str) -> u8 {
    match level {
        "N5" => 0,
        "N4" => 1,
        _ => 2,
    }
}

/// How well `field` matches `query` (both lowercase): 0 = equal (or equal to one of the
/// `/`, `,`, `;` separated meanings), 1 = starts with it, 2 = contains it.
fn rank(field: &str, query: &str) -> Option<u8> {
    let field = field.to_lowercase();
    if field == query
        || field
            .split(['/', ',', ';'])
            .any(|part| part.trim() == query)
    {
        Some(0)
    } else if field.starts_with(query) {
        Some(1)
    } else if field.contains(query) {
        Some(2)
    } else {
        None
    }
}

impl Pack {
    /// Parse a pack from its JSON.
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        let raw: Raw = serde_json::from_str(json)?;
        let mut order: Vec<usize> = (0..raw.vocab.len()).collect();
        order.sort_by_key(|&i| {
            let v = &raw.vocab[i];
            (level_rank(&v.level), v.lesson, v.order)
        });
        let mut seen = HashSet::new();
        order.retain(|&i| seen.insert(raw.vocab[i].word.clone()));
        Ok(Self {
            vocab: raw.vocab,
            grammar: raw.grammar,
            kana: with_long_marks(raw.kana),
            path: order,
        })
    }

    /// The vocabulary in teaching order: N5 by (lesson, order), then N4. Each word once.
    pub fn path(&self) -> impl Iterator<Item = &Vocab> {
        self.path.iter().map(|&i| &self.vocab[i])
    }

    /// The entry for exactly this word or reading (the one earliest on the path).
    pub fn find(&self, text: &str) -> Option<&Vocab> {
        self.path()
            .find(|v| v.word == text)
            .or_else(|| self.path().find(|v| v.reading == text))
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

    /// Whether `text` is exactly one kana (or long-mark drill item) of the pack, in either script.
    pub fn is_kana(&self, text: &str) -> bool {
        self.kana().any(|k| k.char == text)
    }

    /// The vocabulary entries that match `query` on word, reading, romaji or English meaning
    /// (ignoring case), best first: exact matches, then prefixes, then the rest, each in
    /// teaching order. Grammar points whose title matches follow when there is room.
    pub fn search(&self, query: &str, limit: usize) -> Vec<Hit<'_>> {
        let query = query.trim().to_lowercase();
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut hits: Vec<(u8, usize, &Vocab)> = self
            .path()
            .enumerate()
            .filter_map(|(position, v)| {
                let best = [&v.word, &v.reading, &v.romaji, &v.meaning]
                    .into_iter()
                    .filter_map(|field| rank(field, &query))
                    .min()?;
                Some((best, position, v))
            })
            .collect();
        hits.sort_by_key(|&(best, position, _)| (best, position));
        let mut found: Vec<Hit<'_>> = hits
            .into_iter()
            .take(limit)
            .map(|(_, _, v)| Hit::Vocab(v))
            .collect();
        let room = limit - found.len();
        found.extend(
            self.grammar
                .iter()
                .filter(|g| g.title.to_lowercase().contains(&query))
                .take(room)
                .map(Hit::Grammar),
        );
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_pack_parses_and_is_big() {
        let pack = Pack::parse(PACK_JSON).unwrap();
        assert!(pack.vocab.len() > 2000);
        assert!(pack.grammar.len() > 50);
        assert!(pack.hiragana().count() >= 71);
        assert!(pack.katakana().count() >= 71 + LONG_MARKS.len());
        assert!(!super::pack().path().next().unwrap().word.is_empty());
    }

    #[test]
    fn kana_come_hiragana_first_and_the_long_mark_items_follow_n() {
        let pack = super::pack();
        let all: Vec<&Kana> = pack.kana().collect();
        let first_kata = all.iter().position(|k| k.kind == "katakana").unwrap();
        assert!(all[..first_kata].iter().all(|k| k.kind == "hiragana"));
        assert!(all[first_kata..].iter().all(|k| k.kind == "katakana"));
        assert!(pack.is_kana("ア") && pack.is_kana("あ") && pack.is_kana("カー"));
        assert!(!pack.is_kana("ー") && !pack.is_kana("a"));
        // No katakana shares a character with a hiragana: progress keys cannot collide.
        let mut seen = HashSet::new();
        assert!(all.iter().all(|k| seen.insert(k.char.as_str())));
        let long: Vec<&str> = pack
            .katakana()
            .skip_while(|k| k.row != "n-solo")
            .skip(1)
            .take(3)
            .map(|k| k.char.as_str())
            .collect();
        assert_eq!(long, ["カー", "ミー", "ルー"]);
    }

    #[test]
    fn the_path_is_n5_then_n4_by_lesson_and_order_without_repeats() {
        let path: Vec<&Vocab> = super::pack().path().collect();
        assert_eq!(path[0].word, "こんにちは");
        let first_n4 = path.iter().position(|v| v.level == "N4").unwrap();
        assert!(path[..first_n4].iter().all(|v| v.level == "N5"));
        assert!(path[first_n4..].iter().all(|v| v.level == "N4"));
        for pair in path[..first_n4].windows(2) {
            assert!((pair[0].lesson, pair[0].order) <= (pair[1].lesson, pair[1].order));
        }
        let words: HashSet<&str> = path.iter().map(|v| v.word.as_str()).collect();
        assert_eq!(words.len(), path.len());
    }

    fn tiny() -> Pack {
        Pack::parse(
            r#"{"vocab":[
              {"word":"雨","reading":"あめ","romaji":"ame","meaning":"rain","level":"N5","lesson":2,"order":1},
              {"word":"飴","reading":"あめ","romaji":"ame","meaning":"candy","level":"N5","lesson":1,"order":2},
              {"word":"雨具","reading":"あまぐ","romaji":"amagu","meaning":"rain gear","level":"N4","lesson":1,"order":1},
              {"word":"水","reading":"みず","romaji":"mizu","meaning":"Water / cold drink","level":"N5","lesson":1,"order":1}
            ],"grammar":[{"title":"〜たい (tai) — want to","structure":"Verb stem + たい","meaning":"want to"}]}"#,
        )
        .unwrap()
    }

    fn words(hits: &[Hit<'_>]) -> Vec<String> {
        hits.iter()
            .map(|h| match h {
                Hit::Vocab(v) => v.word.clone(),
                Hit::Grammar(g) => g.title.clone(),
            })
            .collect()
    }

    #[test]
    fn search_matches_word_reading_romaji_and_meaning() {
        let pack = tiny();
        assert_eq!(words(&pack.search("雨", 5)), ["雨", "雨具"]);
        assert_eq!(words(&pack.search("ame", 5)), ["飴", "雨"]);
        assert_eq!(words(&pack.search("あめ", 5)), ["飴", "雨"]);
        assert_eq!(words(&pack.search("WATER", 5)), ["水"]);
        assert_eq!(words(&pack.search("cold drink", 5)), ["水"]);
        assert!(pack.search("zzz", 5).is_empty());
        assert!(pack.search("  ", 5).is_empty());
    }

    #[test]
    fn exact_matches_come_before_prefix_and_contains_matches() {
        let pack = tiny();
        // "rain" is exact for 雨 and a prefix of "rain gear".
        assert_eq!(words(&pack.search("rain", 5)), ["雨", "雨具"]);
        assert_eq!(words(&pack.search("ain", 5)), ["雨", "雨具"]);
        assert_eq!(pack.search("ame", 1).len(), 1);
    }

    #[test]
    fn grammar_fills_the_room_left() {
        let pack = tiny();
        assert_eq!(words(&pack.search("want", 5)), ["〜たい (tai) — want to"]);
        assert_eq!(pack.search("tai", 5).len(), 1);
    }

    #[test]
    fn find_takes_a_word_or_a_reading() {
        let pack = tiny();
        assert_eq!(pack.find("雨").unwrap().reading, "あめ");
        assert_eq!(pack.find("みず").unwrap().word, "水");
        assert!(pack.find("nothing").is_none());
    }
}
