//! The move to the deck. Before the deck existed the tutor taught words from a built-in
//! pack and the progress file knew only their written form. Whenever the deck is opened, every
//! such word the learner has practised that it lacks is copied into it with its reading and meaning, so
//! no progress is lost and the review can still ask for it.
//!
//! The table of those words (`content/legacy_words.tsv`: word, reading, meaning) exists only for
//! this. It can be deleted, with this module, once the move has run on the learner's machine.

use std::collections::HashMap;

use super::{Deck, DeckItem, Kind, Trust};
use crate::kana;
use crate::romaji;
use crate::srs::Progress;

/// The words of the old pack: `word<TAB>reading<TAB>meaning`.
const LEGACY_WORDS: &str = include_str!("../../content/legacy_words.tsv");

/// Copy every word with progress that the deck does not have into it. Copying twice changes
/// nothing, so a progress file that comes back from a backup migrates again. Returns how many
/// were copied.
pub fn migrate(deck: &mut Deck, progress: &Progress) -> usize {
    let legacy = legacy_words();
    let table = kana::table();
    let mut copied = 0;
    for key in progress.keys() {
        if table.is_kana(key) || key.contains('|') || deck.get(key).is_some() {
            continue;
        }
        if let Some((reading, meaning)) = legacy.get(key) {
            deck.put(DeckItem {
                text: key.to_owned(),
                kana: romaji::hiragana(reading),
                en: accepted(meaning),
                hint: None,
                tag: None,
                kinds: vec![Kind::Say],
                trust: if romaji::is_kana(key) {
                    Trust::Verified
                } else {
                    Trust::Unverified
                },
                ..Default::default()
            });
            copied += 1;
        }
    }
    copied
}

/// The old words by their written form, with the reading and the meaning.
fn legacy_words() -> HashMap<&'static str, (&'static str, &'static str)> {
    LEGACY_WORDS
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            Some((parts.next()?, (parts.next()?, parts.next()?)))
        })
        .collect()
}

/// The answers a meaning stands for: `Hello / Good afternoon` is two; a part with a note in
/// brackets is also accepted without it.
fn accepted(meaning: &str) -> Vec<String> {
    let mut answers: Vec<String> = Vec::new();
    for part in meaning
        .split(['/', ';'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        for answer in [part.to_owned(), without_brackets(part)] {
            if !answer.is_empty() && !answers.contains(&answer) {
                answers.push(answer);
            }
        }
    }
    answers
}

/// `part` without any `(...)` note.
fn without_brackets(part: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in part.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
    }

    #[test]
    fn a_word_with_progress_is_copied_with_its_reading_and_meaning() {
        let mut progress = Progress::default();
        progress.record("こんにちは", true, day());
        progress.record("水", false, day());
        progress.record("あ", true, day());
        progress.record("r|水", true, day());
        progress.record("not in the old table", true, day());
        let mut deck = Deck::default();
        assert_eq!(migrate(&mut deck, &progress), 2);
        let hello = deck.get("こんにちは").unwrap();
        assert_eq!(hello.kana, "こんにちは");
        assert_eq!(hello.en, ["Hello", "Good afternoon"]);
        assert_eq!(
            (hello.kinds.as_slice(), hello.trust),
            (&[Kind::Say][..], Trust::Verified)
        );
        let water = deck.get("水").unwrap();
        assert_eq!(
            (water.kana.as_str(), water.trust),
            ("みず", Trust::Unverified)
        );
        // Kana, prefixed keys and unknown words are left alone.
        assert_eq!(deck.len(), 2);
    }

    #[test]
    fn it_never_overwrites_what_the_model_taught_and_copies_what_is_missing_later() {
        let mut progress = Progress::default();
        progress.record("水", true, day());
        let mut deck = Deck::default();
        deck.put(DeckItem {
            text: "水".into(),
            kana: "みず".into(),
            en: vec!["water".into()],
            hint: None,
            tag: None,
            kinds: vec![Kind::Say],
            trust: Trust::Verified,
            ..Default::default()
        });
        assert_eq!(migrate(&mut deck, &progress), 0);
        assert_eq!(deck.get("水").unwrap().en, ["water"]);
        // A progress file restored later brings its words along: running again copies them.
        progress.record("火", true, day());
        assert_eq!(migrate(&mut deck, &progress), 1);
        assert_eq!(migrate(&mut deck, &progress), 0);
        assert_eq!(deck.get("火").unwrap().kana, "ひ");
    }

    #[test]
    fn meanings_split_on_slashes_and_drop_notes_in_brackets() {
        assert_eq!(accepted("Water / cold drink"), ["Water", "cold drink"]);
        assert_eq!(accepted("to eat (food)"), ["to eat (food)", "to eat"]);
        assert_eq!(accepted("yes; right"), ["yes", "right"]);
    }

    #[test]
    fn the_old_table_is_all_kana_readings_and_has_the_first_words() {
        let words = legacy_words();
        assert!(words.len() > 1_800);
        assert!(words.values().all(|(reading, _)| romaji::is_kana(reading)));
        assert_eq!(words["こんにちは"].1, "Hello / Good afternoon");
    }
}
