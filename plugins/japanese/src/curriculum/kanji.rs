//! The kanji flow. The model picks the kanji and their example words (the order, N5 then N4, is
//! its to plan); the engine checks every reading and teaches each kanji in three steps: a note
//! (what it means, and the words it is in), each word echoed, and each word read.
//!
//! A kanji is not an item of the review of its own: what is reviewed is reading its words, which
//! is what a reader needs. The words carry the tag `kanji:食`.

use std::collections::BTreeSet;

use crate::engine::{DrillItem, Note};
use crate::items::{Deck, facet_key};
use crate::srs::Progress;

/// The tag of the words that teach `glyph`.
pub fn tag(glyph: &str) -> String {
    format!("kanji:{glyph}")
}

/// Whether `c` is a kanji.
pub fn is_kanji(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c) || c == '々'
}

/// The kanji the learner has met: those whose words they have practised.
pub fn known(deck: &Deck, progress: &Progress) -> BTreeSet<char> {
    deck.iter()
        .filter(|item| {
            item.kinds
                .iter()
                .any(|kind| progress.started(&facet_key(*kind, &item.text)))
        })
        .filter_map(|item| item.tag.as_deref()?.strip_prefix("kanji:"))
        .flat_map(str::chars)
        .collect()
}

/// Why `word` cannot teach `glyph` yet, if it cannot: it must contain the kanji, and any other
/// kanji in it must already be known.
pub fn unfit(glyph: &str, word: &str, known: &BTreeSet<char>) -> Option<String> {
    if !word.contains(glyph) {
        return Some(format!("「{word}」 does not contain {glyph}, left out"));
    }
    let unmet = word
        .chars()
        .find(|c| is_kanji(*c) && !glyph.contains(*c) && !known.contains(c))?;
    Some(format!(
        "「{word}」 has the kanji {unmet}, which the learner has not met, left out"
    ))
}

/// The note step of a kanji: it means `meaning`, it is in `words` (text and reading), and the
/// model's memory aid `hint` follows. The spoken line names the words by their readings; the
/// card line has the meaning and the words with their readings.
pub fn note(glyph: &str, meaning: &str, hint: Option<&str>, words: &[(&str, &str)]) -> DrillItem {
    let said: Vec<String> = words
        .iter()
        .map(|(_, kana)| format!("「{kana}」"))
        .collect();
    let mut spoken = format!(
        "This kanji means \"{meaning}\". You will meet it in {}.",
        said.join(" and ")
    );
    if let Some(hint) = hint
        .map(|h| h.trim().trim_end_matches('.'))
        .filter(|h| !h.is_empty())
    {
        spoken.push_str(&format!(" One way to remember it: {hint}."));
    }
    let shown: Vec<String> = words
        .iter()
        .map(|(text, kana)| format!("{text} ({kana})"))
        .collect();
    DrillItem {
        key: format!("k|{glyph}"),
        text: glyph.to_owned(),
        fresh: true,
        note: Some(Note {
            spoken,
            card: format!("{meaning} · {}", shown.join(" · ")),
        }),
        ..DrillItem::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_must_contain_its_kanji_and_only_other_kanji_already_met() {
        let met: BTreeSet<char> = ['飲'].into_iter().collect();
        assert_eq!(unfit("食", "食べる", &met), None);
        assert_eq!(unfit("食", "飲食", &met), None);
        assert!(
            unfit("食", "飲む", &met)
                .unwrap()
                .contains("does not contain 食")
        );
        assert!(unfit("食", "食堂", &met).unwrap().contains("kanji 堂"));
    }

    #[test]
    fn the_kanji_met_are_those_whose_words_were_practised() {
        use crate::items::{DeckItem, Kind};
        let mut deck = Deck::default();
        for (text, tag) in [("食べる", "kanji:食"), ("飲む", "kanji:飲"), ("雨", "N5")] {
            deck.put(DeckItem {
                text: text.into(),
                kana: "x".into(),
                kinds: vec![Kind::Read],
                tag: Some(tag.into()),
                ..Default::default()
            });
        }
        let mut progress = Progress::default();
        progress.record(
            "r|食べる",
            true,
            chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        );
        assert_eq!(known(&deck, &progress), ['食'].into_iter().collect());
    }

    #[test]
    fn a_note_says_the_meaning_and_the_words_by_their_readings() {
        let item = note(
            "食",
            "eat",
            Some("A roof over a pot."),
            &[("食べる", "たべる"), ("食事", "しょくじ")],
        );
        let note = item.note.as_ref().unwrap();
        assert_eq!(
            note.spoken,
            "This kanji means \"eat\". You will meet it in 「たべる」 and 「しょくじ」. One way to remember it: A roof over a pot."
        );
        assert_eq!(note.card, "eat · 食べる (たべる) · 食事 (しょくじ)");
        assert_eq!(tag("食"), "kanji:食");
        assert!(item.fresh);
    }
}
