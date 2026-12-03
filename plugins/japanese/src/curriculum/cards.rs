//! Dealing the cards the model sent: each reading is checked, each item is kept in the deck, and
//! the drill items are made. The model is told what was changed or left out, so it can say so
//! and send the card again.

use std::collections::BTreeSet;

use super::{deck_item, kanji};
use crate::engine::DrillItem;
use crate::items::parse::Draft;
use crate::items::verify::{self, Checked};
use crate::items::{Deck, DeckItem, Trust, facet_key};
use crate::profile::KnownKana;
use crate::reading::Analyzer;
use crate::srs::Progress;

/// What dealing the cards made.
#[derive(Debug, Default)]
pub struct Dealt {
    /// The items of the drill, in order.
    pub items: Vec<DrillItem>,
    /// The keys whose reading could not be confirmed.
    pub unverified: Vec<String>,
    /// The keys practised but not recorded: a kind that is only recorded alone (`mean`) on a card
    /// that has another kind to carry its review.
    pub practice: Vec<String>,
    /// What the model should be told: readings replaced, cards left out.
    pub told: Vec<String>,
    /// The topics of the lesson.
    pub tags: Vec<String>,
}

/// What the dealer needs to know.
pub struct Table<'a> {
    /// The voice's dictionary.
    pub analyzer: &'a dyn Analyzer,
    /// What the learner has done.
    pub progress: &'a Progress,
    /// The kana the learner has started.
    pub known: &'a KnownKana,
    /// The kanji the learner has met, so a word that needs another one is not taught yet.
    pub kanji: &'a BTreeSet<char>,
    /// Cards with kana the learner cannot read yet are left out (the learner's preference).
    pub gated: bool,
}

/// Deal `drafts`. With `kanji` each draft is a kanji and its example words. `Err` when nothing
/// can be drilled, with the reasons.
pub fn deal(
    drafts: &[Draft],
    kanji: bool,
    table: &Table,
    deck: &mut Deck,
) -> Result<Dealt, String> {
    if table.gated && table.known.is_empty() {
        return Err(
            "The learner has not started any kana yet, so they cannot read cards. \
                    Teach kana first: japanese start focus=kana."
                .to_owned(),
        );
    }
    let mut dealt = Dealt::default();
    for draft in drafts {
        let tags = if kanji {
            deal_kanji(draft, table, deck, &mut dealt)
        } else {
            deal_word(draft, draft.tag.clone(), table, deck, &mut dealt)
                .map(|_| draft.tag.clone())
                .into_iter()
                .collect()
        };
        dealt.tags.extend(tags.into_iter().flatten());
    }
    if dealt.items.iter().all(|i| i.is_note()) {
        return Err(format!("Nothing to drill. {}", dealt.told.join(" ")));
    }
    Ok(dealt)
}

/// A kanji: its words are dealt, and a note about it goes before them.
fn deal_kanji(
    draft: &Draft,
    table: &Table,
    deck: &mut Deck,
    dealt: &mut Dealt,
) -> Vec<Option<String>> {
    let glyph = draft.text.as_str();
    let (Some(meaning), false) = (draft.en.first(), draft.examples.is_empty()) else {
        dealt.told.push(format!(
            "「{glyph}」 needs `en` (its meaning) and `ex` (its words)."
        ));
        return Vec::new();
    };
    let tag = kanji::tag(glyph);
    let before = dealt.items.len();
    let mut words: Vec<(String, String)> = Vec::new();
    for example in &draft.examples {
        if let Some(why) = kanji::unfit(glyph, &example.text, table.kanji) {
            dealt.told.push(why);
            continue;
        }
        if let Some(kana) = deal_word(example, Some(tag.clone()), table, deck, dealt) {
            words.push((example.text.clone(), kana));
        }
    }
    if words.is_empty() {
        return Vec::new();
    }
    let shown: Vec<(&str, &str)> = words
        .iter()
        .map(|(t, k)| (t.as_str(), k.as_str()))
        .collect();
    let note = kanji::note(glyph, meaning, draft.hint.as_deref(), &shown);
    dealt.items.insert(before, note);
    vec![Some(tag)]
}

/// One word: its reading is checked, it is kept in the deck, and an item is made for each kind.
/// Returns its reading, or `None` when it was left out.
fn deal_word(
    draft: &Draft,
    tag: Option<String>,
    table: &Table,
    deck: &mut Deck,
    dealt: &mut Dealt,
) -> Option<String> {
    let text = draft.text.as_str();
    let Checked {
        kana,
        alt,
        trust,
        tones,
        note,
    } = match verify::verify(table.analyzer, text, draft.reading.as_deref()) {
        Ok(checked) => checked,
        Err(why) => {
            dealt.told.push(why);
            return None;
        }
    };
    dealt.told.extend(note);
    if table.gated && !table.known.reads(&kana) {
        dealt.told.push(format!(
            "「{text}」 uses kana the learner has not started, left out"
        ));
        return None;
    }
    let before = deck.get(text);
    let mut kinds = before.map(|d| d.kinds.clone()).unwrap_or_default();
    for kind in &draft.kinds {
        if !kinds.contains(kind) {
            kinds.push(*kind);
        }
    }
    let item = DeckItem {
        text: text.to_owned(),
        kana,
        alt,
        en: if draft.en.is_empty() {
            before.map(|d| d.en.clone()).unwrap_or_default()
        } else {
            draft.en.clone()
        },
        hint: draft
            .hint
            .clone()
            .or_else(|| before.and_then(|d| d.hint.clone())),
        tag: tag.or_else(|| before.and_then(|d| d.tag.clone())),
        kinds,
        trust,
    };
    for kind in &draft.kinds {
        let key = facet_key(*kind, text);
        let fresh = !table.progress.started(&key);
        let mut made = deck_item(*kind, &item, fresh).drill;
        if kind.spec().pitch {
            made.tones = tones.clone();
        }
        let carried = draft.kinds.iter().any(|other| !other.spec().alone);
        if kind.spec().alone && carried {
            dealt.practice.push(key.clone());
        }
        if trust == Trust::Unverified {
            dealt.unverified.push(key);
        }
        dealt.items.push(made);
    }
    let reading = item.kana.clone();
    deck.put(item);
    Some(reading)
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use serde_json::json;

    use super::*;
    use crate::items::Kind;
    use crate::items::parse::drafts;
    use crate::reading::fake::Fake;

    fn known(kana: &[&str]) -> KnownKana {
        KnownKana::of(kana)
    }

    fn deal_json(
        cards: serde_json::Value,
        kanji: bool,
        known: &KnownKana,
        deck: &mut Deck,
    ) -> Result<Dealt, String> {
        let progress = Progress::default();
        let table = Table {
            kanji: &BTreeSet::new(),
            analyzer: &Fake,
            progress: &progress,
            known,
            gated: !known.is_empty(),
        };
        deal(&drafts(&cards).unwrap(), kanji, &table, deck)
    }

    #[test]
    fn a_word_becomes_an_item_per_kind_and_is_kept_in_the_deck() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([{"t": "雨", "en": "rain", "k": "say,read", "tag": "N5"}]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        let keys: Vec<&str> = dealt.items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["雨", "r|雨"]);
        assert_eq!(dealt.items[0].tones, Some(vec![true, false]));
        assert_eq!(dealt.items[1].tones, None);
        assert!(dealt.items.iter().all(|i| i.fresh && i.kana == "あめ"));
        assert_eq!(dealt.tags, ["N5"]);
        let kept = deck.get("雨").unwrap();
        assert_eq!((kept.kana.as_str(), kept.trust), ("あめ", Trust::Verified));
        assert_eq!(kept.kinds, [Kind::Say, Kind::Read]);
    }

    #[test]
    fn a_corrected_reading_is_told_and_a_reading_nothing_confirms_is_unverified() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([{"t": "日本", "r": "にほん", "en": "Japan"}, {"t": "謎", "r": "なぞ", "en": "riddle"}, {"t": "謎2", "en": "x"}]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        assert_eq!(dealt.items[0].kana, "にほん");
        assert_eq!(dealt.items[0].alt.as_deref(), Some("にっぽん"));
        assert_eq!(dealt.unverified, ["謎"]);
        assert_eq!(dealt.items.len(), 2);
        assert!(
            dealt.told[0].starts_with("日本: you wrote にほん, the dictionary reads にっぽん;")
        );
        assert!(
            dealt
                .told
                .contains(&"no reading for 「謎2」: add `r`".to_owned())
        );
    }

    #[test]
    fn cards_with_kana_not_started_are_left_out_and_with_none_started_nothing_runs() {
        let mut deck = Deck::default();
        let started = known(&["あ", "め"]);
        let dealt = deal_json(
            json!([{"t": "雨", "en": "rain"}, {"t": "橋", "en": "bridge"}]),
            false,
            &started,
            &mut deck,
        )
        .unwrap();
        assert_eq!(dealt.items.len(), 1);
        assert!(dealt.told[0].starts_with("「橋」 uses kana the learner has not started"));
        assert!(deck.get("橋").is_none());
        let progress = Progress::default();
        let none = KnownKana::default();
        let table = Table {
            kanji: &BTreeSet::new(),
            analyzer: &Fake,
            progress: &progress,
            known: &none,
            gated: true,
        };
        let why = deal(
            &drafts(&json!([{"t": "雨", "en": "rain"}])).unwrap(),
            false,
            &table,
            &mut deck,
        )
        .unwrap_err();
        assert!(why.contains("japanese start focus=kana"));
    }

    #[test]
    fn items_already_started_are_not_fresh() {
        let mut deck = Deck::default();
        let mut progress = Progress::default();
        progress.record("雨", true, NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());
        let none = KnownKana::default();
        let table = Table {
            kanji: &BTreeSet::new(),
            analyzer: &Fake,
            progress: &progress,
            known: &none,
            gated: false,
        };
        let dealt = deal(
            &drafts(&json!([{"t": "雨", "en": "rain"}])).unwrap(),
            false,
            &table,
            &mut deck,
        )
        .unwrap();
        assert!(!dealt.items[0].fresh);
    }

    #[test]
    fn a_kanji_gets_a_note_then_its_words_to_read() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([{"t": "食", "en": "eat", "k": "read", "hint": "A roof over a pot.", "ex": ["食べる|to eat", "食事|meal"]}]),
            true,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        let notes: Vec<bool> = dealt.items.iter().map(DrillItem::is_note).collect();
        assert_eq!(notes, [true, false, false]);
        assert_eq!(dealt.items[1].key, "r|食べる");
        assert_eq!(dealt.tags, ["kanji:食"]);
        assert_eq!(deck.get("食べる").unwrap().tag.as_deref(), Some("kanji:食"));
        assert!(
            deck.get("食").is_none(),
            "the kanji itself is not an item of the review"
        );
    }

    #[test]
    fn a_kanji_without_a_meaning_or_words_is_explained() {
        let mut deck = Deck::default();
        let why = deal_json(
            json!([{"t": "食", "k": "read"}]),
            true,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap_err();
        assert!(why.contains("「食」 needs `en`"), "{why}");
    }
}
