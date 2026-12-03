//! What the tutor knows about the learner, kept in `profile.json` beside `progress.json`: which
//! kana rows are known, how much else was taught and is due, whether shapes come before phrases,
//! and the sounds they mix up. The model plans every lesson from this line.
//!
//! Only the preference is typed in by anyone; the rows and the confusions are worked out from the
//! progress each time (see [`Profile::build`]) and written out so they can be read on their own.
//! [`KnownKana`] answers "can the learner read this text yet?", which gates phrases and colours
//! the kana on a word card.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::items::{Deck, Topic, facet_key};
use crate::kana::Table;
use crate::kana::rows;
use crate::srs::Progress;
use crate::store;

/// The most kanji the profile line lists.
const MAX_GLYPHS: usize = 30;

/// How one mora of a text looks to the learner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// A kana they have started.
    Known,
    /// A kana they have not started (hiragana or katakana).
    Unknown,
    /// A kanji.
    Kanji,
    /// Nothing to read (small っ, spaces, punctuation).
    Free,
}

/// The kana the learner has started, to check what they can read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownKana {
    set: BTreeSet<String>,
}

/// Small kana that go with the kana before them and need no lesson of their own. The long mark
/// `ー` only holds the vowel of the kana before it.
const SMALL: &str = "っぁぃぅぇぉゃゅょゎッァィゥェォャュョヮー";

impl KnownKana {
    /// Every kana of the table (hiragana or katakana) that has been practised.
    pub fn from_progress(progress: &Progress, table: &Table) -> Self {
        Self {
            set: table
                .kana()
                .filter(|k| progress.started(&k.char))
                .map(|k| k.char.clone())
                .collect(),
        }
    }

    /// Exactly these kana (tests).
    #[cfg(test)]
    pub fn of(kana: &[&str]) -> Self {
        Self {
            set: kana.iter().map(|k| (*k).to_owned()).collect(),
        }
    }

    /// Whether the learner has started this kana.
    pub fn contains(&self, kana: &str) -> bool {
        self.set.contains(kana)
    }

    /// No kana known at all.
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// The moras of `text` with how each looks: a kana and the small ゃゅょ after it are one.
    pub fn marks(&self, text: &str) -> Vec<(String, Mark)> {
        let chars: Vec<char> = text.chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let mut mora = c.to_string();
            if let Some(&next) = chars.get(i + 1)
                && (("ゃゅょ".contains(next) && is_hiragana(c))
                    || ("ャュョ".contains(next) && is_katakana(c)))
                && !SMALL.contains(c)
            {
                mora.push(next);
                i += 1;
            }
            i += 1;
            let mark = if self.set.contains(&mora) {
                Mark::Known
            } else if SMALL.contains(c) && mora.chars().count() == 1 {
                Mark::Free
            } else if is_hiragana(c) || is_katakana(c) {
                Mark::Unknown
            } else if ('\u{3400}'..='\u{9FFF}').contains(&c) {
                Mark::Kanji
            } else {
                Mark::Free
            };
            out.push((mora, mark));
        }
        out
    }

    /// Whether every mora of `text` is a started kana (or nothing to read): no unknown kana and
    /// no kanji. A reading is checked with this; so is a word, to see if it is written in kana
    /// the learner can read.
    pub fn reads(&self, text: &str) -> bool {
        self.marks(text)
            .iter()
            .all(|(_, mark)| matches!(mark, Mark::Known | Mark::Free))
    }

    /// `text` cut into runs, each marked `true` when it is kana the learner has not started, so
    /// a card can tone them down. Kanji and punctuation count as not unknown.
    pub fn runs(&self, text: &str) -> Vec<(String, bool)> {
        let mut runs: Vec<(String, bool)> = Vec::new();
        for (mora, mark) in self.marks(text) {
            let unknown = mark == Mark::Unknown;
            match runs.last_mut() {
                Some((run, flag)) if *flag == unknown => run.push_str(&mora),
                _ => runs.push((mora, unknown)),
            }
        }
        runs
    }
}

fn is_hiragana(c: char) -> bool {
    ('\u{3041}'..='\u{3096}').contains(&c)
}

fn is_katakana(c: char) -> bool {
    ('\u{30A1}'..='\u{30FF}').contains(&c)
}

/// Two sounds the learner mixed up, and how often.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confusion {
    /// The kana they were asked for.
    pub target: String,
    /// The kana they said instead.
    pub heard: String,
    /// How many times.
    pub count: u32,
}

/// What the learner was taught beyond kana, and how much of it is due.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Taught {
    /// Words and phrases practised.
    pub words: usize,
    /// Of those, how many are due.
    pub words_due: usize,
    /// Kanji practised (each has words that teach it).
    pub kanji: usize,
    /// Of those, how many are due.
    pub kanji_due: usize,
    /// The kanji themselves, the first few.
    #[serde(default)]
    pub glyphs: String,
    /// Grammar points practised.
    pub grammar: usize,
    /// Of those, how many are due.
    pub grammar_due: usize,
    /// Everything that is due and can be asked, kana included.
    pub due: usize,
    /// The topics of the lesson taught last.
    pub recent: Vec<String>,
}

impl Taught {
    /// Count what the deck holds that the learner has practised (any of an item's kinds), and
    /// what of it is due on `today`.
    pub fn count(deck: &Deck, progress: &Progress, today: NaiveDate, due: usize) -> Self {
        let mut taught = Self {
            due,
            recent: deck.recent().to_vec(),
            ..Self::default()
        };
        let mut kanji: BTreeMap<&str, bool> = BTreeMap::new();
        for item in deck.iter() {
            let keys: Vec<String> = item
                .kinds
                .iter()
                .map(|kind| facet_key(*kind, &item.text))
                .collect();
            if !keys.iter().any(|key| progress.started(key)) {
                continue;
            }
            let due = keys.iter().any(|key| progress.is_due(key, today));
            match item.topic() {
                Topic::Word => {
                    taught.words += 1;
                    taught.words_due += usize::from(due);
                }
                Topic::Grammar => {
                    taught.grammar += 1;
                    taught.grammar_due += usize::from(due);
                }
                Topic::Kanji => {
                    let due_before = kanji.entry(item.tag.as_deref().unwrap_or_default());
                    *due_before.or_insert(false) |= due;
                }
            }
        }
        taught.kanji = kanji.len();
        taught.glyphs = kanji
            .keys()
            .filter_map(|tag| tag.strip_prefix("kanji:"))
            .flat_map(str::chars)
            .take(MAX_GLYPHS)
            .collect();
        taught.kanji_due = kanji.values().filter(|due| **due).count();
        taught
    }

    /// `kanji`, with the first of them: `kanji 食飲見`.
    fn kanji_name(&self) -> String {
        match self.glyphs.as_str() {
            "" => "kanji".to_owned(),
            glyphs => format!("kanji {glyphs}"),
        }
    }

    /// What the line says about this: `taught 14 words (3 due), 2 kanji, 1 grammar`, how much
    /// is due in all, and the topics taught last. Nothing for a learner with nothing taught.
    fn parts(&self) -> Vec<String> {
        let part = |n: usize, due: usize, name: &str| {
            let due = if due > 0 {
                format!(" ({due} due)")
            } else {
                String::new()
            };
            (n > 0).then(|| format!("{n} {name}{due}"))
        };
        let counts: Vec<String> = [
            part(
                self.words,
                self.words_due,
                if self.words == 1 { "word" } else { "words" },
            ),
            part(self.kanji, self.kanji_due, &self.kanji_name()),
            part(self.grammar, self.grammar_due, "grammar"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut parts = Vec::new();
        if !counts.is_empty() {
            parts.push(format!("taught {}", counts.join(", ")));
        }
        if self.due > 0 {
            parts.push(format!("{} due now", self.due));
        }
        if !self.recent.is_empty() {
            parts.push(format!("last taught {}", self.recent.join(", ")));
        }
        parts
    }
}

/// The learner, as far as the tutor knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// Rows with every kana started, in teaching order.
    pub known_rows: Vec<String>,
    /// Teach the shapes of kana before phrases that use them (the default).
    #[serde(default = "yes")]
    pub shapes_before_phrases: bool,
    /// The most frequent confusions, most frequent first.
    #[serde(default)]
    pub confusions: Vec<Confusion>,
    /// What else was taught.
    #[serde(default)]
    pub taught: Taught,
}

fn yes() -> bool {
    true
}

/// The most confusions kept in the profile.
const TOP_CONFUSIONS: usize = 3;
/// A confusion this frequent is worth saying out loud.
pub const NOTABLE: u32 = 2;

impl Profile {
    /// The profile for `progress`, with the learner's preference.
    pub fn build(progress: &Progress, table: &Table, shapes_before_phrases: bool) -> Self {
        let known_rows = rows::sequence()
            .iter()
            .filter(|name| {
                let mut kana = table.kana().filter(|k| rows::in_row(name, k)).peekable();
                kana.peek().is_some() && kana.all(|k| progress.started(&k.char))
            })
            .map(|name| (*name).to_owned())
            .collect();
        let confusions = progress
            .confusions()
            .into_iter()
            .take(TOP_CONFUSIONS)
            .map(|(target, heard, count)| Confusion {
                target,
                heard,
                count,
            })
            .collect();
        Self {
            known_rows,
            shapes_before_phrases,
            confusions,
            taught: Taught::default(),
        }
    }

    /// The profile with what the deck holds counted in.
    pub fn with_taught(mut self, taught: Taught) -> Self {
        self.taught = taught;
        self
    }

    /// The saved preference at `path`; shapes first when there is no file or it is unreadable.
    pub fn load_preference(path: &Path) -> bool {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .is_none_or(|profile| profile.shapes_before_phrases)
    }

    /// Write the profile.
    pub fn save(&self, path: &Path) {
        if let Err(error) = store::save(path, self) {
            tracing::warn!(%error, "could not save the Japanese learner profile");
        }
    }

    /// One short line for the model and the start result:
    /// `Learner: knows rows vowels–n; shapes before phrases; mixes up た/だ, す/そ.` Katakana rows
    /// are said apart: `knows katakana rows vowels–k`.
    pub fn line(&self) -> String {
        let (kata, hira): (Vec<String>, Vec<String>) = self
            .known_rows
            .iter()
            .cloned()
            .partition(|row| rows::is_katakana_row(row));
        let mut parts = Vec::new();
        if !hira.is_empty() {
            parts.push(format!("knows rows {}", compress(&hira)));
        }
        if !kata.is_empty() {
            parts.push(format!("knows katakana rows {}", compress(&kata)));
        }
        if parts.is_empty() {
            parts.push("no kana rows known yet".to_owned());
        }
        if self.shapes_before_phrases {
            parts.push("shapes before phrases".to_owned());
        }
        let mixed: Vec<String> = self
            .confusions
            .iter()
            .filter(|c| c.count >= NOTABLE)
            .take(2)
            .map(|c| format!("{}/{}", c.target, c.heard))
            .collect();
        if !mixed.is_empty() {
            parts.push(format!("mixes up {}", mixed.join(", ")));
        }
        parts.extend(self.taught.parts());
        format!("Learner: {}.", parts.join("; "))
    }
}

/// Row names with runs of three or more in teaching order joined: `vowels–n`, `vowels, m`. A
/// katakana row is named without its prefix (the caller says "katakana").
fn compress(known: &[String]) -> String {
    let order = rows::sequence();
    let at = |row: &String| order.iter().position(|name| name == row);
    let name = |row: &String| row.strip_prefix("kata-").unwrap_or(row).to_owned();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < known.len() {
        let mut end = i;
        while end + 1 < known.len()
            && at(&known[end])
                .zip(at(&known[end + 1]))
                .is_some_and(|(a, b)| b == a + 1)
        {
            end += 1;
        }
        if end >= i + 2 {
            parts.push(format!("{}\u{2013}{}", name(&known[i]), name(&known[end])));
        } else {
            parts.extend(known[i..=end].iter().map(name));
        }
        i = end + 1;
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(progress: &mut Progress, kana: &str) {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        for c in kana.chars() {
            progress.record(&c.to_string(), true, day);
        }
    }

    #[test]
    fn kana_are_known_when_started_and_small_ones_come_free() {
        let known = KnownKana::of(&["あ", "さ", "し", "きゃ", "き"]);
        assert!(known.reads("あさ"));
        assert!(!known.reads("あめ"));
        assert!(known.reads("きゃっ"));
        assert!(!known.reads("ぎゃ"));
        // Katakana and kanji are not readable yet.
        assert!(!known.reads("アサ") && !known.reads("朝"));
        // Punctuation and spaces are nothing to read.
        assert!(known.reads("あ さ〜"));
        assert!(!KnownKana::default().reads("あ") && KnownKana::default().is_empty());
    }

    #[test]
    fn a_text_is_cut_into_known_and_unknown_runs() {
        let known = KnownKana::of(&["あ", "さ"]);
        assert_eq!(
            known.runs("あさめも"),
            [("あさ".to_owned(), false), ("めも".to_owned(), true)]
        );
        // Kanji are not marked unknown: the card only tones down kana.
        assert_eq!(known.runs("朝あ"), [("朝あ".to_owned(), false)]);
    }

    #[test]
    fn the_profile_lists_whole_rows_and_a_short_line() {
        let table = crate::kana::table();
        let mut progress = Progress::default();
        start(
            &mut progress,
            "あいうえおかきくけこさしすせそたちつてとなにぬねの",
        );
        // Half a row is not a known row.
        start(&mut progress, "はひ");
        for _ in 0..3 {
            progress.confuse("だ", "た");
        }
        progress.confuse("す", "そ");
        let profile = Profile::build(&progress, table, true);
        assert_eq!(profile.known_rows, ["vowels", "k", "s", "t", "n"]);
        assert_eq!(
            profile.line(),
            "Learner: knows rows vowels\u{2013}n; shapes before phrases; mixes up だ/た."
        );
        assert_eq!(profile.confusions[0].count, 3);
        let line = Profile::build(&Progress::default(), table, false).line();
        assert_eq!(line, "Learner: no kana rows known yet.");
        assert_eq!(
            compress(&["vowels".into(), "m".into(), "t".into()]),
            "vowels, m, t"
        );
    }

    #[test]
    fn the_preference_is_kept_in_the_file_and_defaults_to_shapes_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        assert!(Profile::load_preference(&path));
        let profile = Profile::build(&Progress::default(), crate::kana::table(), false);
        profile.save(&path);
        assert!(!Profile::load_preference(&path));
        std::fs::write(&path, "not json").unwrap();
        assert!(Profile::load_preference(&path));
        std::fs::write(&path, r#"{"known_rows":[]}"#).unwrap();
        assert!(Profile::load_preference(&path));
    }

    #[test]
    fn katakana_are_known_when_started_and_the_long_mark_and_small_kana_come_free() {
        let known = KnownKana::of(&["コ", "ヒ", "キャ", "キ"]);
        assert!(known.reads("コーヒー"));
        assert!(known.reads("キャッ"));
        assert!(!known.reads("キョ") && !known.reads("コーヒ\u{3042}"));
        // Hiragana are not known because the katakana are.
        assert!(!known.reads("こ"));
        assert_eq!(
            known.runs("コーサ"),
            [("コー".to_owned(), false), ("サ".to_owned(), true)]
        );
    }

    #[test]
    fn the_profile_names_katakana_rows_apart_from_hiragana_rows() {
        let table = crate::kana::table();
        let mut progress = Progress::default();
        start(&mut progress, "あいうえお");
        start(&mut progress, "アイウエオカキクケコサシスセソ");
        let profile = Profile::build(&progress, table, true);
        assert_eq!(
            profile.known_rows,
            ["vowels", "kata-vowels", "kata-k", "kata-s"]
        );
        assert_eq!(
            profile.line(),
            "Learner: knows rows vowels; knows katakana rows vowels\u{2013}s; shapes before phrases."
        );
        let mut only = Progress::default();
        start(&mut only, "アイウエオ");
        assert_eq!(
            Profile::build(&only, table, false).line(),
            "Learner: knows katakana rows vowels."
        );
        // The known kana of the learner include katakana.
        assert!(KnownKana::from_progress(&progress, table).contains("ソ"));
        assert!(!KnownKana::from_progress(&progress, table).contains("そ"));
        // An old profile file (no katakana rows) is read as it was.
        let old: Profile = serde_json::from_str(r#"{"known_rows":["vowels","k"]}"#).unwrap();
        assert_eq!(
            old.line(),
            "Learner: knows rows vowels, k; shapes before phrases."
        );
    }
}
