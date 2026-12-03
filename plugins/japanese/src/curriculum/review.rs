//! The review: everything that is due, kana and taught items together, resolved from the
//! progress keys without asking the model anything.

use chrono::NaiveDate;

use super::{Item, deck_item, kana_item};
use crate::items::{Deck, Trust, parse_key};
use crate::kana::Table;
use crate::srs::Progress;

/// The most items one review hands over.
pub const MAX_REVIEW: usize = 8;

/// The most items of an unconfirmed reading one review takes: they are practised, not recorded,
/// so they come last and are few.
const MAX_UNCONFIRMED: usize = 2;

/// The items due on `today`, oldest first, up to [`MAX_REVIEW`], with no two neighbours on the
/// same text or topic when it can be helped. Items whose reading nothing confirmed come last,
/// at most [`MAX_UNCONFIRMED`]. A due key that nothing resolves is left out.
pub fn due_items(progress: &Progress, deck: &Deck, table: &Table, today: NaiveDate) -> Vec<Item> {
    let confirmed = |item: &Item| {
        deck.get(&item.drill.text)
            .is_none_or(|d| d.trust == Trust::Verified)
    };
    let (sure, unsure): (Vec<Item>, Vec<Item>) = progress
        .due_keys(today)
        .into_iter()
        .filter_map(|key| resolve(key, deck, table))
        .partition(confirmed);
    let room = MAX_REVIEW.saturating_sub(sure.len().min(MAX_REVIEW));
    let mut items: Vec<Item> = sure.into_iter().take(MAX_REVIEW).collect();
    items = interleave(items, deck);
    items.extend(unsure.into_iter().take(room.min(MAX_UNCONFIRMED)));
    items
}

/// How many keys are due on `today` that can be asked: a key nothing resolves is not a review.
pub fn due_count(progress: &Progress, deck: &Deck, table: &Table, today: NaiveDate) -> usize {
    progress
        .due_keys(today)
        .into_iter()
        .filter(|key| resolve(key, deck, table).is_some())
        .count()
}

/// The item a progress key stands for: a kana of the table, or a facet of a deck item.
pub fn resolve(key: &str, deck: &Deck, table: &Table) -> Option<Item> {
    if let Some(kana) = table.kana().find(|k| k.char == key) {
        return Some(kana_item(kana));
    }
    let (kind, text) = parse_key(key);
    Some(deck_item(kind, deck.get(text)?, false))
}

/// `items` reordered so that neighbours do not share a text (two kinds of one word) or a tag:
/// the next item that differs is taken ahead of one that does not. Everything else stays in
/// order.
fn interleave(items: Vec<Item>, deck: &Deck) -> Vec<Item> {
    let tag_of = |item: &Item| deck.get(&item.drill.text).and_then(|d| d.tag.clone());
    let mut rest = items;
    let mut out: Vec<Item> = Vec::with_capacity(rest.len());
    while !rest.is_empty() {
        let last = out.last();
        let differs = |item: &Item, tag: bool| {
            last.is_none_or(|l| {
                item.drill.text != l.drill.text && (!tag || tag_of(item) != tag_of(l))
            })
        };
        let pick = rest
            .iter()
            .position(|item| differs(item, true))
            .or_else(|| rest.iter().position(|item| differs(item, false)))
            .unwrap_or(0);
        out.push(rest.remove(pick));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::items::{DeckItem, Kind, Trust};
    use crate::kana;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    fn put(deck: &mut Deck, text: &str, kana: &str, tag: Option<&str>) {
        deck.put(DeckItem {
            text: text.to_owned(),
            kana: kana.to_owned(),
            en: vec![format!("meaning of {text}")],
            hint: None,
            tag: tag.map(str::to_owned),
            kinds: vec![Kind::Say, Kind::Read],
            trust: Trust::Verified,
            ..Default::default()
        });
    }

    #[test]
    fn kana_and_each_facet_of_a_word_are_resolved_from_their_keys() {
        let mut deck = Deck::default();
        put(&mut deck, "食べる", "たべる", None);
        let table = kana::table();
        let a = resolve("あ", &deck, table).unwrap();
        assert_eq!((a.drill.kind, a.drill.kana.as_str()), (Kind::Read, "あ"));
        let say = resolve("食べる", &deck, table).unwrap();
        assert_eq!(say.drill.kind, Kind::Say);
        assert_eq!(say.line(), "食べる (たべる): meaning of 食べる");
        let read = resolve("r|食べる", &deck, table).unwrap();
        assert_eq!(
            (read.drill.kind, read.key.as_str()),
            (Kind::Read, "r|食べる")
        );
        assert_eq!(read.drill.answers, ["meaning of 食べる"]);
        assert!(resolve("謎", &deck, table).is_none());
        assert!(
            resolve("m|食べる", &deck, table)
                .unwrap()
                .drill
                .kind
                .spec()
                .in_english
        );
    }

    #[test]
    fn the_queue_mixes_kana_words_and_kanji_oldest_first_and_skips_the_unknown() {
        let mut deck = Deck::default();
        put(&mut deck, "食べる", "たべる", Some("kanji:食"));
        let mut progress = Progress::default();
        progress.record("r|食べる", true, day(1));
        progress.record("あ", true, day(1));
        progress.record("謎", true, day(1));
        progress.record("食べる", true, day(2));
        let queue = due_items(&progress, &deck, kana::table(), day(9));
        let keys: Vec<&str> = queue.iter().map(|i| i.key.as_str()).collect();
        // Due the same day come in a scrambled order, the day-2 one last. 謎 is not in the deck.
        let mut first_two = keys[..2].to_vec();
        first_two.sort_unstable();
        assert_eq!(first_two, ["r|食べる", "あ"]);
        assert_eq!(keys[2], "食べる");
        assert!(due_items(&progress, &deck, kana::table(), day(1)).is_empty());
    }

    #[test]
    fn neighbours_share_neither_a_text_nor_a_tag_when_another_item_can_come_between() {
        let mut deck = Deck::default();
        for (text, tag) in [
            ("一", "kanji:a"),
            ("二", "kanji:a"),
            ("三", "food"),
            ("四", "kanji:a"),
        ] {
            put(&mut deck, text, "いち", Some(tag));
        }
        let item = |key: &str, text: &str| {
            let mut item = deck_item(Kind::Say, deck.get(text).unwrap(), false);
            item.drill.key = key.to_owned();
            item
        };
        // Three share a tag: the odd one out goes between the first two, the rest keep order.
        let items = vec![
            item("一", "一"),
            item("二", "二"),
            item("三", "三"),
            item("四", "四"),
        ];
        let texts: Vec<String> = interleave(items, &deck)
            .into_iter()
            .map(|i| i.drill.text)
            .collect();
        assert_eq!(texts, ["一", "三", "二", "四"]);
        // Two kinds of one word are not neighbours either (雨 and r|雨).
        let items = vec![item("一", "一"), item("r|一", "一"), item("三", "三")];
        let keys: Vec<String> = interleave(items, &deck)
            .into_iter()
            .map(|i| i.drill.key)
            .collect();
        assert_eq!(keys, ["一", "三", "r|一"]);
    }

    #[test]
    fn an_unconfirmed_reading_comes_last_and_only_two_of_them_are_asked() {
        let mut deck = Deck::default();
        let mut progress = Progress::default();
        for (n, text) in ["甲", "乙", "丙", "丁", "戊"].into_iter().enumerate() {
            put(&mut deck, text, "こう", None);
            if n < 4 {
                let mut item = deck.get(text).unwrap().clone();
                item.trust = Trust::Unverified;
                deck.put(item);
            }
            progress.record(text, true, day(1));
        }
        let queue = due_items(&progress, &deck, kana::table(), day(9));
        let texts: Vec<&str> = queue.iter().map(|i| i.drill.text.as_str()).collect();
        assert_eq!(texts[0], "戊", "the confirmed one first");
        assert_eq!(texts.len(), 3, "and two of the four unconfirmed: {texts:?}");
    }

    #[test]
    fn the_order_of_one_days_reviews_is_the_same_all_day_and_changes_with_the_day() {
        let mut progress = Progress::default();
        for i in 0..12 {
            progress.record(&format!("k{i:02}"), true, day(1));
        }
        let today = progress.due_keys(day(5));
        assert_eq!(today, progress.due_keys(day(5)));
        assert_ne!(today, progress.due_keys(day(6)));
        assert_eq!(today.len(), 12);
    }
}
