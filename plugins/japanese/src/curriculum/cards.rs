//! Dealing the cards the model sent: each reading is checked, each item is kept in the deck, and
//! the drill items are made. The model is told what was changed or left out, so it can say so
//! and send the card again.

use std::collections::BTreeSet;

use super::{deck_item, grammar, kanji};
use crate::engine::DrillItem;
use crate::items::parse::Draft;
use crate::items::verify::{self, Checked};
use crate::items::{BLANK, Deck, DeckItem, Fill, Kind, Trust, facet_key};
use crate::profile::KnownKana;
use crate::reading::Analyzer;
use crate::romaji;
use crate::srs::Progress;

/// The most items one lesson asks: more is more than a session holds, so the rest is named and
/// left for the next one.
pub const MAX_ITEMS: usize = 12;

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
    /// Words that are mixed up with each other, to hear side by side: the key of the item they
    /// follow, and the word it is mixed up with.
    pub pairs: Vec<(String, DrillItem)>,
    /// The forms made by rule, each with its reading, for the model to look over.
    pub forms: Vec<(String, String)>,
    /// What did not fit in the lesson.
    left: Vec<String>,
}

impl Dealt {
    /// Whether the lesson holds as many items as it may ([`MAX_ITEMS`]).
    fn full(&self) -> bool {
        self.items.iter().filter(|i| !i.is_note()).count() >= MAX_ITEMS
    }

    /// Whether `what` has to wait for the next lesson: the lesson is full. It is named then.
    fn defers(&mut self, what: impl Into<String>) -> bool {
        let full = self.full();
        if full {
            self.left.push(what.into());
        }
        full
    }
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
        if dealt.defers(&draft.text) {
            continue;
        }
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
    if !dealt.left.is_empty() {
        let left = dealt.left.join(", ");
        dealt.told.push(format!(
            "a lesson holds {MAX_ITEMS} items; send next time: {left}"
        ));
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
        if dealt.defers(&example.text) {
            continue;
        }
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
/// The forms it is asked to make, and the word it is mixed up with, are dealt after it. Returns
/// its reading, or `None` when it was left out.
fn deal_word(
    draft: &Draft,
    tag: Option<String>,
    table: &Table,
    deck: &mut Deck,
    dealt: &mut Dealt,
) -> Option<String> {
    let text = draft.text.as_str();
    let (checked, fill) = match check_reading(draft, table.analyzer) {
        Ok(found) => found,
        Err(why) => {
            dealt.told.push(why);
            return None;
        }
    };
    let Checked {
        kana,
        alt,
        trust,
        tones,
        note,
    } = checked;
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
        fill,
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
    let first = dealt.items.len();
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
    if let Some(partner) = draft.vs.as_deref().and_then(|vs| partner(vs, table, dealt)) {
        let target = dealt.items[first].key.clone();
        dealt.pairs.push((target, partner));
    }
    if let Some((group, forms)) = &draft.conjugate {
        deal_forms(draft, (*group, forms), &reading, table, deck, dealt);
    }
    Some(reading)
}

/// The reading of a card, checked. For a cloze it is that of the sentence with its blank filled,
/// and the word of the blank, which the sentence must have in it.
fn check_reading(
    draft: &Draft,
    analyzer: &dyn Analyzer,
) -> Result<(Checked, Option<Fill>), String> {
    let Some(word) = &draft.fill else {
        let checked = verify::verify(analyzer, &draft.text, draft.reading.as_deref())?;
        return Ok((checked, None));
    };
    let filled = draft.text.replacen(BLANK, word, 1);
    let sentence = verify::verify(analyzer, &filled, draft.reading.as_deref())?;
    let found = verify::verify(analyzer, word, None).map_err(|_| {
        format!("「{word}」 cannot be read without the voice dictionary: write the `fill` in kana")
    })?;
    if !verify::contains_sound(&sentence.kana, &found.kana) {
        return Err(format!(
            "「{filled}」 reads {}, which has no {} in it: left out",
            sentence.kana, found.kana
        ));
    }
    let fill = Fill {
        text: word.clone(),
        kana: spoken_particle(found.kana),
    };
    Ok((sentence, Some(fill)))
}

/// A lone は or へ is the particle, said わ or え: written so, the scorer does not hear it as "ha".
fn spoken_particle(kana: String) -> String {
    match kana.as_str() {
        "は" => "わ".to_owned(),
        "へ" => "え".to_owned(),
        _ => kana,
    }
}

/// The word `text` is mixed up with, as an item to hear beside it. It is left out (and the model
/// told) when its reading cannot be confirmed: it is spoken, so it must be right.
fn partner(text: &str, table: &Table, dealt: &mut Dealt) -> Option<DrillItem> {
    match verify::verify(table.analyzer, text, None) {
        Ok(found) if found.trust == Trust::Verified => Some(DrillItem {
            key: facet_key(Kind::Say, text),
            text: text.to_owned(),
            romaji: romaji::to_romaji(&found.kana),
            kana: found.kana,
            ..DrillItem::default()
        }),
        _ => {
            dealt.told.push(format!(
                "「{text}」 could not be read to compare with, left out"
            ));
            None
        }
    }
}

/// The forms asked for of a verb or an adjective: each is made by rule (see [`grammar`]) from
/// the text and from its reading, and is kept only when the voice's dictionary reads the text
/// as the rule says. The others are dropped, and the model is told.
fn deal_forms(
    draft: &Draft,
    (group, forms): (grammar::Group, &[grammar::Form]),
    reading: &str,
    table: &Table,
    deck: &mut Deck,
    dealt: &mut Dealt,
) {
    let meaning = draft.en.first().map_or("", String::as_str);
    if let Err(why) = grammar::check(group, &draft.text, reading) {
        dealt.told.push(why);
        return;
    }
    for &form in forms {
        if dealt.defers(format!("{} ({})", draft.text, form.spec().label)) {
            continue;
        }
        let made = grammar::conjugate(group, form, &draft.text)
            .zip(grammar::conjugate(group, form, reading));
        let Some((text, kana)) = made else {
            dealt.told.push(format!(
                "「{}」 does not end like that group of word: no {} form",
                draft.text,
                form.spec().label
            ));
            continue;
        };
        if !verify::confirms(table.analyzer, &text, &kana) {
            dealt.told.push(format!(
                "「{text}」 left out: the dictionary does not read it {kana}"
            ));
            continue;
        }
        let card = Draft {
            text,
            reading: Some(kana),
            en: vec![format!("{meaning} ({})", form.spec().label)],
            kinds: vec![Kind::Say],
            ..Draft::default()
        };
        let tag = format!("grammar:{}", form.spec().label);
        if let Some(kana) = deal_word(&card, Some(tag.clone()), table, deck, dealt) {
            dealt.tags.push(tag);
            dealt.forms.push((card.text, kana));
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use serde_json::json;

    use super::*;
    use crate::items::parse::drafts;
    use crate::items::{Fill, Kind};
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
    fn a_cloze_is_checked_as_the_filled_sentence_and_keeps_its_blank_in_the_deck() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([{"t": "私は＿を食べます", "r": "わたしはりんごをたべます", "fill": "りんご", "en": "I eat an apple"}]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        let [item] = &dealt.items[..] else {
            panic!("{:?}", dealt.items)
        };
        assert_eq!(item.key, "c|私は＿を食べます");
        assert_eq!(item.kind, Kind::Cloze);
        assert_eq!(item.text, "私は＿を食べます");
        assert_eq!(item.kana, "わたしはりんごをたべます");
        let blank = item.blank.as_ref().unwrap();
        assert_eq!(blank.filled, "私はりんごを食べます");
        assert_eq!(
            (blank.fill.text.as_str(), blank.fill.kana.as_str()),
            ("りんご", "りんご")
        );
        assert_eq!(item.tones, None, "a cloze's pitch is not checked");
        let kept = deck.get("私は＿を食べます").unwrap();
        assert_eq!(kept.trust, Trust::Verified);
        assert_eq!(
            kept.fill,
            Some(Fill {
                text: "りんご".into(),
                kana: "りんご".into()
            })
        );
        assert_eq!(kept.filled().as_deref(), Some("私はりんごを食べます"));
        // Back from the deck it is the same item.
        let again = crate::curriculum::deck_item(Kind::Cloze, kept, true).drill;
        assert_eq!(again.blank, item.blank);
    }

    #[test]
    fn a_cloze_whose_sentence_cannot_be_read_or_lacks_its_word_is_left_out() {
        let mut deck = Deck::default();
        let why = deal_json(
            json!([
                {"t": "謎は＿です", "fill": "なぞ", "en": "x"},
                {"t": "私は＿を食べます", "r": "わたしはりんごをたべます", "fill": "みかん", "en": "x"},
            ]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap_err();
        assert!(why.starts_with("Nothing to drill."), "{why}");
        assert!(why.contains("no reading for 「謎はなぞです」"), "{why}");
        assert!(why.contains("has no みかん in it"), "{why}");
        assert_eq!(deck.len(), 0);
    }

    #[test]
    fn a_listen_card_is_an_english_answer_recorded_only_alone() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([{"t": "雨", "en": "rain", "k": "listen"}, {"t": "橋", "en": "bridge", "k": "listen,say"}]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        let keys: Vec<&str> = dealt.items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["l|雨", "l|橋", "橋"]);
        assert!(dealt.items.iter().take(2).all(|i| i.kind == Kind::Listen));
        // With another kind to carry the review, the listening is practice.
        assert_eq!(dealt.practice, ["l|橋"]);
    }

    /// The texts and readings of the items of a dealt conjugation.
    fn made(dealt: &Dealt) -> Vec<(&str, &str)> {
        dealt
            .items
            .iter()
            .map(|i| (i.text.as_str(), i.kana.as_str()))
            .collect()
    }

    #[test]
    fn forms_made_by_rule_are_kept_only_when_the_dictionary_reads_them_the_same_way() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([
                {"t": "食べる", "en": "eat", "g": "ichidan"},
                {"t": "飲む", "en": "drink", "g": "godan", "forms": "te,ta"},
            ]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        assert_eq!(
            made(&dealt),
            [
                ("食べる", "たべる"),
                ("食べます", "たべます"),
                ("食べて", "たべて"),
                ("食べない", "たべない"),
                ("食べた", "たべた"),
                ("飲む", "のむ"),
                ("飲んで", "のんで"),
                ("飲んだ", "のんだ"),
            ]
        );
        let polite = deck.get("食べます").unwrap();
        assert_eq!(polite.en, ["eat (polite)"]);
        assert_eq!(polite.tag.as_deref(), Some("grammar:polite"));
        assert_eq!(polite.trust, Trust::Verified);
        assert!(dealt.tags.contains(&"grammar:past".to_owned()));
        assert!(dealt.told.is_empty(), "{:?}", dealt.told);
    }

    #[test]
    fn a_form_the_dictionary_reads_another_way_or_not_at_all_is_dropped_and_told() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([
                {"t": "行く", "en": "go", "g": "godan"},
                {"t": "食う", "en": "eat roughly", "g": "ichidan", "forms": "masu"},
            ]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        // 行って is read おこなって: dropped, the rest stay.
        let texts: Vec<&str> = dealt.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["行く", "行きます", "行かない", "行った", "食う"]);
        assert!(
            dealt.told.contains(
                &"「行って」 left out: the dictionary does not read it いって".to_owned()
            )
        );
        // 食う is not an ichidan verb (it does not end in る): no form at all.
        assert!(
            dealt
                .told
                .iter()
                .any(|t| t.starts_with("「食う」 does not end like that group"))
        );
        assert!(deck.get("行って").is_none());
        // What was not dealt is not a topic taught.
        assert!(
            !dealt.tags.contains(&"grammar:te-form".to_owned()),
            "{:?}",
            dealt.tags
        );
        // What was made is listed with its reading, for the model to look over.
        assert!(
            dealt
                .forms
                .contains(&("行きます".to_owned(), "いきます".to_owned()))
        );
        assert!(!dealt.forms.iter().any(|(text, _)| text == "行って"));
    }

    #[test]
    fn a_group_that_cannot_be_right_makes_no_forms_and_the_model_is_told_why() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([
                {"t": "帰る", "r": "かえる", "en": "return", "g": "ichidan"},
                {"t": "かえる", "en": "return or change", "g": "godan"},
                {"t": "あがる", "en": "go up", "g": "ichidan"},
            ]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        assert!(
            dealt
                .told
                .contains(&"「帰る」 is godan, not ichidan".to_owned())
        );
        assert!(dealt.told.iter().any(|t| t.contains("「かえる」 could be")));
        assert!(
            dealt
                .told
                .iter()
                .any(|t| t.contains("「あがる」 cannot be ichidan"))
        );
        assert!(dealt.forms.is_empty());
        assert_eq!(
            dealt.items.len(),
            3,
            "the words themselves are still taught"
        );
    }

    #[test]
    fn a_lesson_holds_twelve_items_and_names_what_is_left_for_next_time() {
        let words = [
            "あか", "あお", "あき", "あさ", "あし", "あせ", "あな", "あね", "あに", "あめ", "いえ",
            "いけ",
        ];
        let cards: Vec<serde_json::Value> = words
            .iter()
            .map(|w| json!({"t": w, "en": "x", "k": "say,read"}))
            .collect();
        let mut deck = Deck::default();
        let dealt = deal_json(json!(cards), false, &KnownKana::default(), &mut deck).unwrap();
        // Two items a card: six cards fill the lesson, the other six wait.
        assert_eq!(dealt.items.len(), 12);
        let left = words[6..].join(", ");
        assert_eq!(
            dealt.told,
            [format!(
                "a lesson holds {MAX_ITEMS} items; send next time: {left}"
            )]
        );
        assert!(deck.get("あな").is_none());
        // The forms of a verb wait too, by name, once the lesson is full.
        let mut cards: Vec<serde_json::Value> = words[..11]
            .iter()
            .map(|w| json!({"t": w, "en": "x"}))
            .collect();
        cards.push(json!({"t": "食べる", "en": "eat", "g": "ichidan", "forms": "masu,te"}));
        let mut deck = Deck::default();
        let dealt = deal_json(json!(cards), false, &KnownKana::default(), &mut deck).unwrap();
        assert_eq!(dealt.items.len(), 12);
        assert_eq!(
            dealt.told,
            ["a lesson holds 12 items; send next time: 食べる (polite), 食べる (te-form)"]
        );
        assert!(dealt.forms.is_empty() && deck.get("食べます").is_none());
    }

    #[test]
    fn a_particle_blank_is_kept_as_it_sounds() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([{"t": "私＿りんごを食べます", "r": "わたしはりんごをたべます", "fill": "は", "en": "I eat an apple"}]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        let blank = dealt.items[0].blank.as_ref().unwrap();
        assert_eq!(
            (blank.fill.text.as_str(), blank.fill.kana.as_str()),
            ("は", "わ")
        );
        assert_eq!(
            deck.get("私＿りんごを食べます")
                .unwrap()
                .fill
                .as_ref()
                .unwrap()
                .kana,
            "わ"
        );
    }

    #[test]
    fn a_kanji_blank_cannot_be_read_without_the_dictionary() {
        struct Silent;
        impl Analyzer for Silent {
            fn analyze(&self, _: &str) -> Result<crate::reading::Analysis, String> {
                Err("no voice".into())
            }
        }
        let progress = Progress::default();
        let none = KnownKana::default();
        let table = Table {
            kanji: &BTreeSet::new(),
            analyzer: &Silent,
            progress: &progress,
            known: &none,
            gated: false,
        };
        let cards = json!([{"t": "＿へ行きます", "r": "がっこうへいきます", "fill": "学校", "en": "go to school"}]);
        let why = deal(
            &drafts(&cards).unwrap(),
            false,
            &table,
            &mut Deck::default(),
        )
        .unwrap_err();
        assert!(
            why.contains(
                "「学校」 cannot be read without the voice dictionary: write the `fill` in kana"
            ),
            "{why}"
        );
    }

    #[test]
    fn a_word_it_is_mixed_up_with_is_dealt_beside_the_card() {
        let mut deck = Deck::default();
        let dealt = deal_json(
            json!([{"t": "おばあさん", "en": "grandmother", "vs": "おばさん"}, {"t": "雨", "en": "rain", "vs": "謎"}]),
            false,
            &KnownKana::default(),
            &mut deck,
        )
        .unwrap();
        assert_eq!(dealt.pairs.len(), 1);
        let (target, partner) = &dealt.pairs[0];
        assert_eq!(target, "おばあさん");
        assert_eq!(
            (partner.text.as_str(), partner.kana.as_str()),
            ("おばさん", "おばさん")
        );
        assert!(
            dealt
                .told
                .contains(&"「謎」 could not be read to compare with, left out".to_owned())
        );
        assert!(
            deck.get("おばさん").is_none(),
            "only a word to hear, not to learn"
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
