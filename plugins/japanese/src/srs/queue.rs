//! What to practise now: the due items first, then new ones.

use chrono::NaiveDate;

use super::{Progress, schedule};

/// A number for `key` that is the same all of `day` and unrelated to the key's spelling
/// (FNV-1a over the key and the day).
fn scramble(key: &str, day: NaiveDate) -> u64 {
    let day = day.to_string();
    let hash = day
        .bytes()
        .chain(key.bytes())
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    hash ^ (hash >> 29)
}

impl Progress {
    /// Whether `key` was practised before and is due on `today` (or earlier).
    pub fn is_due(&self, key: &str, today: NaiveDate) -> bool {
        self.items.get(key).is_some_and(|e| e.due <= today)
    }

    /// The keys due on `today` (or earlier) with the day each fell due, oldest first, then by key.
    fn due(&self, today: NaiveDate) -> Vec<(NaiveDate, &str)> {
        let mut due: Vec<(NaiveDate, &str)> = self
            .items
            .iter()
            .filter(|(_, e)| e.due <= today)
            .map(|(key, e)| (e.due, key.as_str()))
            .collect();
        due.sort();
        due
    }

    /// Every key that is due on `today` (or earlier), oldest due first. Keys due the same day
    /// come in an order that changes from day to day (so the same ones do not always lead, and
    /// the same neighbours do not always follow each other) but is the same all day.
    pub fn due_keys(&self, today: NaiveDate) -> Vec<&str> {
        let mut due = self.due(today);
        due.sort_by_key(|(day, key)| (*day, scramble(key, today)));
        due.into_iter().map(|(_, key)| key).collect()
    }

    /// The keys among `universe` that are due on `today` (or earlier), oldest due first, then by
    /// key.
    pub fn due_among(&self, today: NaiveDate, universe: &[&str]) -> Vec<String> {
        self.due(today)
            .into_iter()
            .map(|(_, key)| key)
            .filter(|key| universe.contains(key))
            .map(str::to_owned)
            .collect()
    }

    /// Whether any word was answered on `day`.
    pub fn practised_on(&self, day: NaiveDate) -> bool {
        self.items
            .values()
            .any(|e| schedule::last_answered(e) == Some(day))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    #[test]
    fn the_due_keys_of_a_universe_come_oldest_first_then_by_key() {
        let universe = ["a", "b", "c", "d"];
        let mut p = Progress::default();
        p.record("c", true, day(1)); // due day 2
        p.record("a", true, day(1));
        p.record("a", true, day(2)); // a was answered twice: due much later
        p.record("b", true, day(1)); // due day 2
        assert!(p.due_among(day(1), &universe).is_empty());
        assert_eq!(p.due_among(day(3), &universe), ["b", "c"]);
        assert_eq!(p.due_among(day(8), &universe), ["b", "c", "a"]);
    }

    #[test]
    fn other_focuses_do_not_leak_into_a_universe() {
        let mut p = Progress::default();
        p.record("あ", true, day(1));
        p.record("水", true, day(1));
        assert_eq!(p.due_among(day(2), &["水"]), ["水"]);
        assert_eq!(p.due_among(day(2), &["あ"]), ["あ"]);
    }
}
