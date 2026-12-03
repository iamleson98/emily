//! Spaced repetition: a Leitner box per word, saved in `progress.json`.
//!
//! A word starts in box 0. A correct answer moves it up one box, a wrong one back to box 1. The
//! box decides when the word is due again (see [`INTERVALS`]). Nothing here reads the clock: the
//! caller passes today's date, so the schedule is deterministic in tests.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};

/// Days until a word is due again, by box. Box 0 means "again today".
pub const INTERVALS: [u64; 7] = [0, 1, 2, 4, 7, 15, 30];

/// The most due words one plan returns.
pub const MAX_DUE: usize = 10;

/// What is known about one word (or kana).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Leitner box, `0..INTERVALS.len()`.
    #[serde(rename = "box")]
    pub level: u8,
    /// When it is due again.
    pub due: NaiveDate,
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
    items: BTreeMap<String, Entry>,
    /// Sounds mixed up with each other, keyed `target>heard` (the kana asked for, then the kana
    /// that was heard), with how many times.
    #[serde(default)]
    confusions: BTreeMap<String, u32>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Progress {
    /// Load `path`. A missing file starts fresh; a file that does not parse is kept as
    /// `<path>.bak` and a fresh start is made, so a bad file never blocks practice.
    pub fn load(path: &Path) -> Self {
        let mut progress = match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
                tracing::warn!(%error, path = %path.display(), "progress file is corrupt; starting fresh");
                let mut backup = path.as_os_str().to_owned();
                backup.push(".bak");
                if let Err(error) = fs::rename(path, PathBuf::from(backup)) {
                    tracing::warn!(%error, "could not keep a backup of the corrupt progress file");
                }
                Self::default()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "cannot read the progress file");
                Self::default()
            }
        };
        progress.path = Some(path.to_owned());
        progress
    }

    /// Write the file (temp file, then rename, so a crash never leaves half a file). A progress
    /// with no path (tests) saves nothing.
    pub fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut temp = path.as_os_str().to_owned();
        temp.push(".tmp");
        let temp = PathBuf::from(temp);
        fs::write(&temp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&temp, path)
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
            },
        );
    }

    /// The kana among `keys` that were practised, with how often each was answered wrong.
    pub fn misses(&self, keys: &[&str]) -> Vec<(String, u32)> {
        keys.iter()
            .filter_map(|key| Some(((*key).to_owned(), self.items.get(*key)?.wrong)))
            .collect()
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

    /// Record an answer on `today`. Right moves the word up a box, wrong back to box 1; either
    /// way it is due again `INTERVALS[box]` days later.
    pub fn record(&mut self, key: &str, correct: bool, today: NaiveDate) {
        let entry = self.items.entry(key.to_owned()).or_insert(Entry {
            level: 0,
            due: today,
            first: today,
            correct: 0,
            wrong: 0,
        });
        let top = (INTERVALS.len() - 1) as u8;
        if correct {
            entry.level = (entry.level + 1).min(top);
            entry.correct += 1;
        } else {
            entry.level = 1;
            entry.wrong += 1;
        }
        let days = INTERVALS[usize::from(entry.level)];
        entry.due = today.checked_add_days(Days::new(days)).unwrap_or(today);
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

    /// Whether `key` was practised before and is due on `today` (or earlier).
    pub fn is_due(&self, key: &str, today: NaiveDate) -> bool {
        self.items.get(key).is_some_and(|e| e.due <= today)
    }

    /// How many words were practised before and are due on `today` (or earlier).
    pub fn due_count(&self, today: NaiveDate) -> usize {
        self.items.values().filter(|e| e.due <= today).count()
    }

    /// Whether any word was answered on `day`. An answer sets `due` to the day plus the box's
    /// interval, so the day of the last answer is `due` minus that interval.
    pub fn practised_on(&self, day: NaiveDate) -> bool {
        self.items.values().any(|e| {
            let days = INTERVALS[usize::from(e.level).min(INTERVALS.len() - 1)];
            e.level >= 1 && e.due.checked_sub_days(Days::new(days)) == Some(day)
        })
    }

    /// How often `target` was mixed up with `heard`.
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

    /// What to practise on `today` out of `universe` (the keys of one focus, in teaching
    /// order): the due ones first (oldest due first, at most [`MAX_DUE`]), then new ones, up to
    /// `new_per_day` for the whole day (words first practised today count).
    pub fn plan(&self, today: NaiveDate, new_per_day: usize, universe: &[&str]) -> Vec<String> {
        let members: HashSet<&str> = universe.iter().copied().collect();
        let mut due: Vec<(&NaiveDate, &String)> = self
            .items
            .iter()
            .filter(|(key, e)| e.due <= today && members.contains(key.as_str()))
            .map(|(key, e)| (&e.due, key))
            .collect();
        due.sort();
        let mut plan: Vec<String> = due
            .into_iter()
            .take(MAX_DUE)
            .map(|(_, key)| key.clone())
            .collect();
        let started_today = self
            .items
            .iter()
            .filter(|(key, e)| e.first == today && members.contains(key.as_str()))
            .count();
        let room = new_per_day.saturating_sub(started_today);
        plan.extend(
            universe
                .iter()
                .filter(|key| !self.started(key))
                .take(room)
                .map(|key| (*key).to_owned()),
        );
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    #[test]
    fn right_answers_climb_the_boxes_and_space_out() {
        let mut p = Progress::default();
        let mut today = day(1);
        let mut gaps = Vec::new();
        for _ in 0..7 {
            p.record("水", true, today);
            let due = p.get("水").unwrap().due;
            gaps.push((due - today).num_days());
            today = due;
        }
        // 0 -> box 1 (1 d), 2 (2 d), 3 (4 d), 4 (7 d), 5 (15 d), 6 (30 d), stays at the top.
        assert_eq!(gaps, [1, 2, 4, 7, 15, 30, 30]);
        assert_eq!(p.get("水").unwrap().level, 6);
        assert_eq!(p.get("水").unwrap().correct, 7);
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
    fn a_wrong_answer_goes_back_to_box_one() {
        let mut p = Progress::default();
        for _ in 0..4 {
            p.record("水", true, day(1));
        }
        assert_eq!(p.get("水").unwrap().level, 4);
        p.record("水", false, day(10));
        let e = p.get("水").unwrap();
        assert_eq!(e.level, 1);
        assert_eq!(e.due, day(11));
        assert_eq!(e.wrong, 1);
        assert_eq!(e.first, day(1));
    }

    #[test]
    fn a_new_word_answered_wrong_starts_in_box_one() {
        let mut p = Progress::default();
        p.record("火", false, day(3));
        assert_eq!(p.get("火").unwrap().level, 1);
        assert_eq!(p.get("火").unwrap().due, day(4));
    }

    #[test]
    fn the_plan_has_due_words_oldest_first_then_new_ones() {
        let universe = ["a", "b", "c", "d", "e", "f"];
        let mut p = Progress::default();
        p.record("c", true, day(1)); // due day 2
        p.record("a", true, day(1));
        p.record("a", true, day(2)); // due day 4
        p.record("b", true, day(1)); // due day 2
        // Three words were started on day 1, which uses up a daily allowance of two.
        assert!(p.plan(day(1), 2, &universe).is_empty());
        // Day 3: c and b are due (day 2), a is not (day 4). Names sort within a day.
        assert_eq!(p.plan(day(3), 2, &universe), ["b", "c", "d", "e"]);
        // Day 4: a is due too, and it is the newest due.
        assert_eq!(p.plan(day(4), 1, &universe), ["b", "c", "a", "d"]);
    }

    #[test]
    fn the_plan_has_at_most_ten_due_words() {
        let keys: Vec<String> = (0..15).map(|i| format!("w{i:02}")).collect();
        let universe: Vec<&str> = keys.iter().map(String::as_str).collect();
        let mut p = Progress::default();
        for k in &keys {
            p.record(k, true, day(1));
        }
        assert_eq!(p.plan(day(5), 0, &universe).len(), MAX_DUE);
    }

    #[test]
    fn new_words_per_day_count_the_ones_already_started_today() {
        let universe = ["a", "b", "c", "d", "e"];
        let mut p = Progress::default();
        assert_eq!(p.plan(day(1), 3, &universe), ["a", "b", "c"]);
        p.record("a", true, day(1));
        p.record("b", false, day(1));
        assert_eq!(p.plan(day(1), 3, &universe), ["c"]);
        // Tomorrow: both are due, and three new ones are allowed again.
        assert_eq!(p.plan(day(2), 3, &universe), ["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn other_focuses_do_not_leak_into_a_plan() {
        let mut p = Progress::default();
        p.record("あ", true, day(1));
        p.record("水", true, day(1));
        assert_eq!(p.plan(day(2), 0, &["水"]), ["水"]);
        assert_eq!(p.plan(day(2), 0, &["あ"]), ["あ"]);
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
        fs::write(&path, "{ not json").unwrap();
        let mut p = Progress::load(&path);
        assert!(!p.started("水"));
        assert_eq!(
            fs::read_to_string(dir.path().join("progress.json.bak")).unwrap(),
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
        assert_eq!(p.get("あ").unwrap().level, 2);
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
