//! What to teach next. [`Curriculum`] looks at the learner's progress and says which kana to
//! practise: what is due, what mix-up deserves a side-by-side step, and which row comes next.
//! It reads nothing but what it is given, so it is easy to test.

use std::collections::HashSet;

use chrono::NaiveDate;

use crate::engine::{Blank, DrillItem};
use crate::items::{Deck, DeckItem, Kind, Trust, facet_key};
use crate::kana::rows::{self, Script};
use crate::kana::{Kana, Table};
use crate::profile::NOTABLE;
use crate::romaji;
use crate::srs::Progress;

pub mod cards;
pub mod grammar;
pub mod kanji;
pub mod review;

/// Most items `start` hands over.
pub const MAX_START_ITEMS: usize = 8;
/// Most characters of items `start` hands over (about 800).
pub const MAX_START_CHARS: usize = 800;
/// Most due reviews a kana `start` with a `row` mixes in before the row's own kana.
const MAX_ROW_REVIEWS: usize = 3;

/// One thing to practise.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// The item as a drill practises it. Its key is what is recorded in the progress (see
    /// [`facet_key`]).
    pub drill: DrillItem,
}

impl std::ops::Deref for Item {
    type Target = DrillItem;

    fn deref(&self) -> &DrillItem {
        &self.drill
    }
}

impl Item {
    /// The reading to show above the word, when it differs.
    pub fn ruby(&self) -> Option<&str> {
        let item = &self.drill;
        (!item.table_kana && item.text != item.kana).then_some(item.kana.as_str())
    }

    /// A short gloss for the card: the meaning, or the romaji of a kana.
    pub fn gloss(&self) -> &str {
        let item = &self.drill;
        if item.table_kana {
            &item.romaji
        } else {
            item.meaning.as_deref().unwrap_or_default()
        }
    }

    /// The one line the model reads: `あ (a)`, or `食べる (たべる): to eat`.
    pub fn line(&self) -> String {
        let item = &self.drill;
        match (item.table_kana, self.ruby()) {
            (true, _) => format!("{} ({})", item.text, item.romaji),
            (false, Some(reading)) => format!("{} ({reading}): {}", item.text, self.gloss()),
            (false, None) => format!("{}: {}", item.text, self.gloss()),
        }
    }
}

/// A kana as an item to practise.
pub fn kana_item(k: &Kana) -> Item {
    Item {
        drill: DrillItem {
            key: k.char.clone(),
            text: k.char.clone(),
            // The scorer reads hiragana: a katakana kana is read the same way.
            kana: romaji::hiragana(&k.char),
            romaji: k.romaji.clone(),
            hint: crate::kana::hints::shape(&k.char),
            table_kana: true,
            ..DrillItem::default()
        },
    }
}

/// An item of the deck practised as `kind`. `fresh` is set when the learner has not started it.
pub fn deck_item(kind: Kind, item: &DeckItem, fresh: bool) -> Item {
    let blank = item.fill.clone().zip(item.filled());
    Item {
        drill: DrillItem {
            key: facet_key(kind, &item.text),
            text: item.text.clone(),
            kana: item.kana.clone(),
            romaji: romaji::to_romaji(&item.kana),
            meaning: item.meaning().map(str::to_owned),
            hint: item.hint.clone(),
            fresh,
            kind,
            answers: item.en.clone(),
            alt: item.alt.clone(),
            blank: blank.map(|(fill, filled)| Blank { filled, fill }),
            ..DrillItem::default()
        },
    }
}

/// How a kana lesson was asked for: what decides which kana come.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// A kana row is practised only with kana already started.
    pub review: bool,
    /// Practise exactly these kana (an "again" after a drill with no row).
    pub only: Option<Vec<String>>,
    /// New kana are held to `new_per_day` (the learner did not name a row).
    pub capped: bool,
    /// The script the learner is working in (`None`: hiragana first, then katakana).
    pub script: Option<Script>,
}

/// What the curriculum looks at: the learner's progress, the day, the settings and the scope.
#[derive(Debug, Clone, Copy)]
pub struct Curriculum<'a> {
    /// What the learner has done so far.
    pub progress: &'a Progress,
    /// The words the learner was taught.
    pub deck: &'a Deck,
    /// The kana table.
    pub table: &'static Table,
    /// Today.
    pub today: NaiveDate,
    /// How many new kana a day the settings allow.
    pub new_per_day: usize,
    /// How the lesson was asked for.
    pub scope: &'a Scope,
}

impl Curriculum<'_> {
    /// The kana to practise for a `start` of kana: exactly `only`, the row asked for, or the
    /// next row.
    pub fn kana_items(&self, row: Option<&str>) -> Vec<Item> {
        match (self.scope.only.as_deref(), row) {
            (Some(keys), _) => keys
                .iter()
                .filter_map(|key| self.table.kana().find(|k| k.char == *key))
                .map(kana_item)
                .collect(),
            (None, Some(row)) => self.row_items(row),
            (None, None) => self.next_row_items(),
        }
    }

    /// What "next" starts after the set `set`, for the end-of-set line: the rest of the row when
    /// kana are left in it, else the next row that has kana not started (the row `answer_more`
    /// starts). `None` when there is nothing more to teach.
    pub fn next_phrase(&self, set: Option<&str>, items: &[DrillItem]) -> Option<String> {
        let set = set?;
        let left = |name: &str| {
            self.table.kana().any(|k| {
                rows::in_row(name, k)
                    && !self.progress.started(&k.char)
                    && !items.iter().any(|i| i.key == k.char)
            })
        };
        if left(set) {
            return Some("the rest of this row".to_owned());
        }
        let mut current = set;
        while let Some(next) = rows::next_after(current) {
            if left(next) {
                return Some(rows::spoken_next(next));
            }
            current = next;
        }
        None
    }

    /// The first row after `row`, in teaching order, that still has kana not started.
    pub fn next_row_with_new(&self, row: &str) -> Option<String> {
        let mut current = row;
        while let Some(next) = rows::next_after(current) {
            if self.has_unstarted(next) {
                return Some(next.to_owned());
            }
            current = next;
        }
        None
    }

    /// The kana group a drill is about: the row asked for, or the group of its new kana when they
    /// all come from one.
    pub fn set_name(&self, row: Option<&str>, items: &[DrillItem]) -> Option<String> {
        if let Some(row) = row {
            return Some(row.to_owned());
        }
        let groups: Vec<String> = items
            .iter()
            .filter(|i| i.fresh)
            .filter_map(|i| self.table.kana().find(|k| k.char == i.key))
            .map(rows::group_of)
            .collect();
        let first = groups.first()?;
        groups.iter().all(|g| g == first).then(|| first.clone())
    }

    /// The confusions a drill over `items` may answer with a contrast step: mixed up at least
    /// [`NOTABLE`] times, and the kana or word asked for is in the drill. For kana a pair worth
    /// comparing (see [`rows::worth_contrast`]) of kana that were both started; for words
    /// another word of the deck. Most frequent first, each with what it was mixed up with.
    pub fn contrast_candidates(&self, items: &[DrillItem]) -> Vec<(String, DrillItem)> {
        self.progress
            .confusions()
            .into_iter()
            .filter(|(_, _, count)| *count >= NOTABLE)
            .filter_map(|(target, heard, count)| {
                let asked = items.iter().find(|i| i.text == target)?;
                let other = if asked.is_kana() {
                    let worth = rows::worth_contrast(&target, &heard, count)
                        && self.progress.started(&target)
                        && self.progress.started(&heard);
                    let kana = self.table.kana().find(|k| k.char == heard);
                    kana.filter(|_| worth).map(|k| kana_item(k).drill)
                } else {
                    let word = self.deck.get(&heard);
                    let word = word.filter(|w| w.trust == Trust::Verified);
                    word.map(|w| deck_item(Kind::Say, w, false).drill)
                };
                Some((asked.key.clone(), other?))
            })
            .collect()
    }

    /// Whether the kana row `row` still has a kana never practised.
    pub fn has_unstarted(&self, row: &str) -> bool {
        self.table
            .kana()
            .any(|k| rows::in_row(row, k) && !self.progress.started(&k.char))
    }

    /// The kana whose confusion the next kana lesson should contrast, if one is notable: the
    /// most frequent mix-up of a pair worth comparing, whose kana has been started.
    fn top_contrast(&self) -> Option<String> {
        self.progress
            .confusions()
            .into_iter()
            .find(|(target, heard, count)| {
                *count >= NOTABLE
                    && rows::worth_contrast(target, heard, *count)
                    && self.progress.started(target)
                    && self.progress.started(heard)
                    && self.table.is_kana(heard)
            })
            .map(|(target, _, _)| target)
    }

    /// How many new kana may still be started today when the learner named no row: `new_per_day`
    /// for the whole day, kana first practised today counted ([`usize::MAX`] when not held).
    fn new_kana_room(&self) -> usize {
        if self.scope.capped {
            self.kana_room_today()
        } else {
            usize::MAX
        }
    }

    /// How many new kana `new_per_day` still allows today, whatever way the drill was asked for
    /// (a set that ends offers its next set only when this is more than it started itself).
    pub fn kana_room_today(&self) -> usize {
        let chars: Vec<&str> = self.table.kana().map(|k| k.char.as_str()).collect();
        self.new_per_day
            .saturating_sub(self.progress.started_on(self.today, &chars))
    }

    /// Kana with no row asked for: what is due, then the kana of the top confusion (so a
    /// contrast follows), then the first unstarted row (cut to fit), then whole rows while they
    /// fit.
    fn next_row_items(&self) -> Vec<Item> {
        // Hiragana come first, then katakana; a script asked for leaves the other one out.
        let kana: Vec<_> = self
            .table
            .kana()
            .filter(|k| {
                self.scope
                    .script
                    .is_none_or(|script| script == Script::of_kana(k))
            })
            .collect();
        let chars: Vec<&str> = kana.iter().map(|k| k.char.as_str()).collect();
        let mut keys = self.progress.due_among(self.today, &chars);
        if let Some(target) = self.top_contrast()
            && !keys.contains(&target)
            && keys.len() < MAX_START_ITEMS
        {
            keys.push(target);
        }
        let mut rows: Vec<(String, Vec<&str>)> = Vec::new();
        for k in kana.iter().filter(|k| !self.progress.started(&k.char)) {
            let group = rows::group_of(k);
            match rows.last_mut() {
                Some((row, chars)) if *row == group => chars.push(&k.char),
                _ => rows.push((group, vec![&k.char])),
            }
        }
        let mut first = true;
        let mut allowed = self.new_kana_room();
        for (_, chars) in rows {
            let room = MAX_START_ITEMS.saturating_sub(keys.len()).min(allowed);
            if room == 0 || (!first && chars.len() > room) {
                break;
            }
            let take: Vec<&str> = chars.into_iter().take(room).collect();
            allowed = allowed.saturating_sub(take.len());
            keys.extend(take.into_iter().map(str::to_owned));
            first = false;
        }
        keys.iter()
            .filter_map(|key| kana.iter().find(|k| k.char == *key))
            .map(|k| kana_item(k))
            .collect()
    }

    /// Kana of the row `row`: a few due reviews first, then the row's unstarted kana. A row
    /// that is fully started is practised as review: its due kana first, then the rest.
    fn row_items(&self, row: &str) -> Vec<Item> {
        let all: Vec<&Kana> = self.table.kana().collect();
        // The due reviews that come first are of the row's own script.
        let script = Script::of_row(row);
        let chars: Vec<&str> = all
            .iter()
            .filter(|k| Script::of_kana(k) == script)
            .map(|k| k.char.as_str())
            .collect();
        let in_row: Vec<&str> = all
            .iter()
            .filter(|k| {
                rows::in_row(row, k) && (!self.scope.review || self.progress.started(&k.char))
            })
            .map(|k| k.char.as_str())
            .collect();
        let mut keys: Vec<String> = self.progress.due_among(self.today, &chars);
        keys.truncate(MAX_ROW_REVIEWS);
        let new: Vec<&str> = in_row
            .iter()
            .copied()
            .filter(|c| !self.progress.started(c))
            .collect();
        if new.is_empty() {
            // Nothing new in the row: its due kana first, then the others, as review.
            let mut review: Vec<String> = self.progress.due_among(self.today, &in_row);
            review.extend(in_row.iter().map(|c| (*c).to_owned()));
            keys = review;
        } else {
            // Only as many new kana as the day allows; the rest of the row waits.
            let room = self.new_kana_room();
            keys.extend(new.iter().take(room).map(|c| (*c).to_owned()));
        }
        let mut seen = HashSet::new();
        keys.retain(|k| seen.insert(k.clone()));
        keys.iter()
            .filter_map(|key| all.iter().find(|k| k.char == *key).copied())
            .map(kana_item)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kana;

    fn put(deck: &mut Deck, text: &str, kana: &str) {
        deck.put(DeckItem {
            text: text.to_owned(),
            kana: kana.to_owned(),
            en: vec![format!("meaning of {text}")],
            kinds: vec![Kind::Say],
            trust: Trust::Verified,
            ..DeckItem::default()
        });
    }

    fn asked(texts: &[&str]) -> Vec<DrillItem> {
        texts
            .iter()
            .map(|text| DrillItem {
                key: (*text).to_owned(),
                text: (*text).to_owned(),
                kana: (*text).to_owned(),
                ..DrillItem::default()
            })
            .collect()
    }

    #[test]
    fn a_word_mixed_up_often_enough_is_paired_with_the_other_word_of_the_deck() {
        let mut deck = Deck::default();
        put(&mut deck, "おばさん", "おばさん");
        put(&mut deck, "おばあさん", "おばあさん");
        let mut progress = Progress::default();
        progress.confuse("おばあさん", "おばさん");
        let scope = Scope::default();
        let curriculum = Curriculum {
            progress: &progress,
            deck: &deck,
            table: kana::table(),
            today: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
            new_per_day: 5,
            scope: &scope,
        };
        let items = asked(&["おばあさん"]);
        // Once is not a habit.
        assert!(curriculum.contrast_candidates(&items).is_empty());
        let mut progress = progress.clone();
        progress.confuse("おばあさん", "おばさん");
        let curriculum = Curriculum {
            progress: &progress,
            ..curriculum
        };
        let found = curriculum.contrast_candidates(&items);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "おばあさん");
        assert_eq!(found[0].1.text, "おばさん");
        // Only when the word asked for is in the drill, and the other is one the deck has.
        assert!(curriculum.contrast_candidates(&asked(&["ほん"])).is_empty());
        let mut progress = progress.clone();
        progress.confuse("ほん", "ぼん");
        progress.confuse("ほん", "ぼん");
        let curriculum = Curriculum {
            progress: &progress,
            ..curriculum
        };
        assert!(curriculum.contrast_candidates(&asked(&["ほん"])).is_empty());
        // A word whose reading nothing confirmed is not put beside another to be said.
        let mut deck = deck.clone();
        deck.put(DeckItem {
            trust: Trust::Unverified,
            ..deck.get("おばさん").unwrap().clone()
        });
        let curriculum = Curriculum {
            deck: &deck,
            progress: &progress,
            ..curriculum
        };
        assert!(curriculum.contrast_candidates(&items).is_empty());
    }
}
