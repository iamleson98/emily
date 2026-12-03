//! Spaced repetition: what the learner has practised, saved in `progress.json`.
//!
//! [`Progress`] is the storage (the entries, the mix-ups, the file). [`schedule`] says when an
//! item is due again after an answer and [`queue`] picks what to practise now. Nothing here reads
//! the clock: the caller passes today's date, so everything is deterministic in tests.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::store;

pub mod queue;
pub mod schedule;

use schedule::Grade;

/// What is known about one word (or kana).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The Leitner box of a file from before the scheduler (`0..INTERVALS.len()`), read to start
    /// the stability from; never written again.
    #[serde(default, rename = "box", skip_serializing)]
    pub level: u8,
    /// When it is due again.
    pub due: NaiveDate,
    /// Stability: the days after which the chance of recalling it falls to 90%. Zero in a file
    /// from before the scheduler; it is then read from `box`.
    #[serde(default)]
    pub s: f64,
    /// Difficulty, 1 (easy) to 10 (hard).
    #[serde(default)]
    pub d: f64,
    /// The day it was last answered.
    #[serde(default)]
    pub last: Option<NaiveDate>,
    /// The day it was first practised.
    pub first: NaiveDate,
    /// Times answered right.
    pub correct: u32,
    /// Times answered wrong.
    pub wrong: u32,
}

/// All entries, keyed by the word as written.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Progress {
    pub(crate) items: BTreeMap<String, Entry>,
    /// Sounds mixed up with each other, keyed `target>heard` (the kana asked for, then the kana
    /// that was heard), with how many times.
    #[serde(default)]
    confusions: BTreeMap<String, u32>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Progress {
    /// Load `path` (see [`store::load`]).
    pub fn load(path: &Path) -> Self {
        let mut progress: Self = store::load(path, "progress");
        progress.path = Some(path.to_owned());
        progress
    }

    /// Write the file. A progress with no path (tests) saves nothing.
    pub fn save(&self) -> io::Result<()> {
        match &self.path {
            Some(path) => store::save(path, self),
            None => Ok(()),
        }
    }

    /// The entry for `key`, if it was ever practised (tests).
    #[cfg(test)]
    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.items.get(key)
    }

    /// Mark `key` as learned long ago, far from due (tests that need kana the learner can read).
    #[cfg(test)]
    pub fn know_for_tests(&mut self, key: &str) {
        let day = |y| NaiveDate::from_ymd_opt(y, 1, 1).unwrap_or_default();
        self.items.insert(
            key.to_owned(),
            Entry {
                level: 6,
                due: day(2099),
                first: day(2026),
                correct: 1,
                wrong: 0,
                s: 365.0,
                d: 5.0,
                last: Some(day(2026)),
            },
        );
    }

    /// The kana among `keys` that were practised, with how often each was answered wrong.
    pub fn misses(&self, keys: &[&str]) -> Vec<(String, u32)> {
        keys.iter()
            .filter_map(|key| Some(((*key).to_owned(), self.items.get(*key)?.wrong)))
            .collect()
    }

    /// Every key that was ever practised.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.items.keys().map(String::as_str)
    }

    /// Whether `key` was ever practised.
    pub fn started(&self, key: &str) -> bool {
        self.items.contains_key(key)
    }

    /// How many of `keys` were first practised on `day`.
    pub fn started_on(&self, day: NaiveDate, keys: &[&str]) -> usize {
        self.items
            .iter()
            .filter(|(key, e)| e.first == day && keys.contains(&key.as_str()))
            .count()
    }

    /// The entry of `key` as it is now, to put back with [`Progress::restore`].
    pub fn snapshot(&self, key: &str) -> Option<Entry> {
        self.items.get(key).cloned()
    }

    /// Put the entry of `key` back as `before` (`None` = it was not practised yet).
    pub fn restore(&mut self, key: &str, before: Option<Entry>) {
        match before {
            Some(entry) => {
                self.items.insert(key.to_owned(), entry);
            }
            None => {
                self.items.remove(key);
            }
        }
    }

    /// Record a clean answer (or a wrong one) on `today` (tests).
    #[cfg(test)]
    pub fn record(&mut self, key: &str, correct: bool, today: NaiveDate) {
        let grade = if correct { Grade::Good } else { Grade::Again };
        self.grade(key, grade, today);
    }

    /// Record an answer graded `grade` on `today` (see [`schedule::next`]).
    pub fn grade(&mut self, key: &str, grade: Grade, today: NaiveDate) {
        let entry = schedule::next(self.items.get(key), grade, today);
        self.items.insert(key.to_owned(), entry);
    }

    /// Count one confusion: `target` was asked for and `heard` was said. Does nothing when
    /// either is empty or they are the same.
    pub fn confuse(&mut self, target: &str, heard: &str) {
        if target.is_empty() || heard.is_empty() || target == heard {
            return;
        }
        *self
            .confusions
            .entry(format!("{target}>{heard}"))
            .or_insert(0) += 1;
    }

    /// A contrast on this pair went well: forget one of the mix-ups, so the "mixes up" line and
    /// the contrasts fade as the learner gets it right.
    pub fn relieve(&mut self, target: &str, heard: &str) {
        let key = format!("{target}>{heard}");
        if let Some(n) = self.confusions.get_mut(&key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.confusions.remove(&key);
            }
        }
    }

    /// How often `target` was mixed up with `heard` (tests).
    #[cfg(test)]
    pub fn confusion_count(&self, target: &str, heard: &str) -> u32 {
        self.confusions
            .get(&format!("{target}>{heard}"))
            .copied()
            .unwrap_or(0)
    }

    /// Every confusion as `(target, heard, count)`, the most frequent first (ties by kana).
    pub fn confusions(&self) -> Vec<(String, String, u32)> {
        let mut all: Vec<(String, String, u32)> = self
            .confusions
            .iter()
            .filter_map(|(key, &n)| {
                let (target, heard) = key.split_once('>')?;
                Some((target.to_owned(), heard.to_owned(), n))
            })
            .collect();
        all.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| (&a.0, &a.1).cmp(&(&b.0, &b.1))));
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    #[test]
    fn confusions_are_counted_ordered_and_saved_with_the_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress.json");
        let mut p = Progress::load(&path);
        p.confuse("だ", "た");
        p.confuse("す", "そ");
        p.confuse("だ", "た");
        p.confuse("だ", "だ");
        p.confuse("", "た");
        assert_eq!(p.confusion_count("だ", "た"), 2);
        assert_eq!(p.confusion_count("た", "だ"), 0);
        // A passed contrast takes one off, and the entry goes at zero.
        p.relieve("だ", "た");
        assert_eq!(p.confusion_count("だ", "た"), 1);
        p.relieve("だ", "た");
        p.relieve("だ", "た");
        assert_eq!(p.confusion_count("だ", "た"), 0);
        assert_eq!(p.confusions().len(), 1);
        p.confuse("だ", "た");
        p.confuse("だ", "た");
        assert_eq!(
            p.confusions(),
            [
                ("だ".to_owned(), "た".to_owned(), 2),
                ("す".to_owned(), "そ".to_owned(), 1)
            ]
        );
        p.save().unwrap();
        let back = Progress::load(&path);
        assert_eq!(back.confusion_count("だ", "た"), 2);
        // An old file without the log still loads.
        std::fs::write(&path, r#"{"items":{}}"#).unwrap();
        assert!(Progress::load(&path).confusions().is_empty());
    }

    #[test]
    fn saving_and_loading_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress.json");
        let mut p = Progress::load(&path);
        p.record("水", true, day(1));
        p.save().unwrap();
        assert!(!dir.path().join("progress.json.tmp").exists());
        let back = Progress::load(&path);
        assert_eq!(back.get("水"), p.get("水"));
        assert!(back.started("水"));
    }

    #[test]
    fn a_missing_file_starts_fresh_without_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let p = Progress::load(&dir.path().join("progress.json"));
        assert!(!p.started("水"));
        assert!(!dir.path().join("progress.json.bak").exists());
    }

    #[test]
    fn a_corrupt_file_is_kept_as_a_backup_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress.json");
        std::fs::write(&path, "{ not json").unwrap();
        let mut p = Progress::load(&path);
        assert!(!p.started("水"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("progress.json.bak")).unwrap(),
            "{ not json"
        );
        p.record("水", true, day(1));
        p.save().unwrap();
        assert!(Progress::load(&path).started("水"));
    }

    #[test]
    fn started_today_and_a_miss_that_can_be_put_back() {
        let mut p = Progress::default();
        p.record("あ", true, day(1));
        p.record("い", true, day(1));
        p.record("う", true, day(2));
        assert_eq!(p.started_on(day(1), &["あ", "い", "う", "え"]), 2);
        assert_eq!(p.started_on(day(1), &["あ"]), 1);
        assert_eq!(p.started_on(day(3), &["あ", "い", "う"]), 0);
        // A miss, then taken back: the entry is as it was.
        let before = p.snapshot("あ");
        p.record("あ", false, day(2));
        assert_eq!(p.get("あ").unwrap().wrong, 1);
        p.restore("あ", before.clone());
        assert_eq!(p.snapshot("あ"), before);
        // A word never practised before goes back to not started.
        let none = p.snapshot("え");
        assert_eq!(none, None);
        p.record("え", false, day(2));
        p.restore("え", none);
        assert!(!p.started("え"));
    }

    #[test]
    fn an_old_file_loads_unchanged_and_hiragana_and_katakana_keys_never_meet() {
        // The file as it was before katakana: no confusions, hiragana keys only.
        let json = r#"{"items":{"あ":{"box":2,"due":"2026-12-05","first":"2026-12-01","correct":2,"wrong":0}}}"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress.json");
        std::fs::write(&path, json).unwrap();
        let mut p = Progress::load(&path);
        assert!(p.started("あ") && !p.started("ア"));
        assert_eq!(p.get("あ").unwrap().correct, 2);
        p.record("ア", false, day(2));
        assert_eq!(p.get("あ").unwrap().correct, 2);
        assert_eq!(p.get("ア").unwrap().wrong, 1);
        p.confuse("ツ", "シ");
        assert_eq!(p.confusion_count("ツ", "シ"), 1);
        assert_eq!(p.confusion_count("つ", "し"), 0);
        p.save().unwrap();
        let again = Progress::load(&path);
        assert!(again.started("あ") && again.started("ア"));
    }
}
