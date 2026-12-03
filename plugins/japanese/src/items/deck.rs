//! The deck: every item the model has taught, kept in `deck.json` so a review needs no model.
//!
//! Only model-written items are here, keyed by their text. Kana come from the kana table and
//! are rebuilt from their key.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::DeckItem;
use crate::store;

/// How many tags of the last lesson the deck remembers for the learner profile.
const RECENT_TAGS: usize = 3;

/// All taught items.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Deck {
    items: BTreeMap<String, DeckItem>,
    /// The tags of the lesson taught last, newest first.
    #[serde(default)]
    recent: Vec<String>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Deck {
    /// Load `path` (see [`store::load`]); a missing file is an empty deck.
    pub fn load(path: &Path) -> Self {
        let mut deck: Self = store::load(path, "deck");
        deck.path = Some(path.to_owned());
        deck
    }

    /// Write the file. A deck with no path (tests) saves nothing.
    pub fn save(&self) -> io::Result<()> {
        match &self.path {
            Some(path) => store::save(path, self),
            None => Ok(()),
        }
    }

    /// The item with this text.
    pub fn get(&self, text: &str) -> Option<&DeckItem> {
        self.items.get(text)
    }

    /// Every item, by text.
    pub fn iter(&self) -> impl Iterator<Item = &DeckItem> {
        self.items.values()
    }

    /// Keep `item`, replacing the one with the same text.
    pub fn put(&mut self, item: DeckItem) {
        self.items.insert(item.text.clone(), item);
    }

    /// The tags of the lesson just taught become the recent ones (at most three, no repeats).
    pub fn taught(&mut self, tags: impl IntoIterator<Item = String>) {
        let mut recent: Vec<String> = Vec::new();
        for tag in tags {
            if !recent.contains(&tag) && recent.len() < RECENT_TAGS {
                recent.push(tag);
            }
        }
        if !recent.is_empty() {
            self.recent = recent;
        }
    }

    /// The tags of the lesson taught last.
    pub fn recent(&self) -> &[String] {
        &self.recent
    }

    /// How many items there are (tests).
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::items::{Kind, Trust};

    fn item(text: &str, tag: Option<&str>) -> DeckItem {
        DeckItem {
            text: text.to_owned(),
            kana: "あめ".to_owned(),
            en: vec!["rain".to_owned()],
            hint: None,
            tag: tag.map(str::to_owned),
            kinds: vec![Kind::Say],
            trust: Trust::Verified,
            ..Default::default()
        }
    }

    #[test]
    fn items_are_kept_by_text_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.json");
        let mut deck = Deck::load(&path);
        assert_eq!(deck.len(), 0);
        deck.put(item("雨", Some("N5")));
        let mut again = item("雨", None);
        again.en = vec!["rain".into(), "the rain".into()];
        deck.put(again.clone());
        deck.save().unwrap();
        let back = Deck::load(&path);
        assert_eq!(back.len(), 1);
        assert_eq!(back.get("雨"), Some(&again));
        assert_eq!(back.get("飴"), None);
    }

    #[test]
    fn the_recent_tags_are_the_last_lessons_up_to_three() {
        let mut deck = Deck::default();
        deck.taught(["N5", "food", "N5", "verbs", "extra"].map(String::from));
        assert_eq!(deck.recent(), ["N5", "food", "verbs"]);
        // A lesson with no tags keeps what was there.
        deck.taught(Vec::new());
        assert_eq!(deck.recent(), ["N5", "food", "verbs"]);
    }

    #[test]
    fn a_bad_file_is_kept_aside_and_an_old_one_without_new_fields_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Deck::load(&path).len(), 0);
        assert!(dir.path().join("deck.json.bak").exists());
        std::fs::write(
            &path,
            r#"{"items":{"雨":{"text":"雨","kana":"あめ","en":["rain"],"kinds":["say"]}}}"#,
        )
        .unwrap();
        let deck = Deck::load(&path);
        assert_eq!(deck.get("雨").unwrap().trust, Trust::Unverified);
    }
}
