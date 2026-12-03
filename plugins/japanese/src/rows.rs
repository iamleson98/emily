//! The kana rows a learner can ask for with `start focus=kana row=...`.
//!
//! Most names are the pack's own rows. The pack keeps all twenty dakuten kana in one row, which
//! is too many for one sitting, so the dakuten kana are also split by the plain kana they come
//! from (が is か with two dots): `dakuten-k`, `dakuten-s`, `dakuten-t` and `dakuten-h`.

use crate::content::Kana;

/// Every name the tool accepts for `row`, in the order a learner meets them.
pub const ROW_NAMES: [&str; 18] = [
    "vowels",
    "k",
    "s",
    "t",
    "n",
    "h",
    "m",
    "y",
    "r",
    "w",
    "n-solo",
    "dakuten-k",
    "dakuten-s",
    "dakuten-t",
    "dakuten-h",
    "dakuten",
    "handakuten",
    "yoon",
];

/// The plain kana each dakuten group starts from.
const DAKUTEN_BASES: [(&str, &str); 4] = [
    ("dakuten-k", "かきくけこ"),
    ("dakuten-s", "さしすせそ"),
    ("dakuten-t", "たちつてと"),
    ("dakuten-h", "はひふへほ"),
];

/// Whether `name` is a row the tool accepts.
pub fn is_row(name: &str) -> bool {
    ROW_NAMES.contains(&name)
}

/// The plain kana a dakuten kana comes from: the one just before it in Unicode (が after か).
fn base_of(voiced: &str) -> Option<char> {
    let mut chars = voiced.chars();
    let c = chars.next().filter(|_| chars.next().is_none())?;
    char::from_u32(u32::from(c).checked_sub(1)?)
}

/// The plain kana and the marked kana made from it (dakuten, then handakuten), position by
/// position.
const PLAIN: &str = "かきくけこさしすせそたちつてとはひふへほはひふへほ";
const MARKED: &str = "がぎぐげござじずぜぞだぢづでどばびぶべぼぱぴぷぺぽ";

/// The plain kana a marked kana (が, ぱ) is made from, and whether the mark is the small circle.
pub fn plain_of(marked: &str) -> Option<(char, bool)> {
    let mut chars = marked.chars();
    let c = chars.next().filter(|_| chars.next().is_none())?;
    let at = MARKED.chars().position(|m| m == c)?;
    Some((PLAIN.chars().nth(at)?, at >= 20))
}

/// Whether `a` and `b` are a plain kana and its marked form, in either order (か and が).
pub fn is_marked_pair(a: &str, b: &str) -> bool {
    let from =
        |marked: &str, plain: &str| plain_of(marked).is_some_and(|(p, _)| p.to_string() == plain);
    from(a, b) || from(b, a)
}

/// The finest row name `kana` belongs to: `dakuten-k` for が, `handakuten` for ぱ, else its pack
/// row.
pub fn group_of(kana: &Kana) -> String {
    match (kana.row.as_str(), plain_of(&kana.char)) {
        ("dakuten", Some((plain, false))) => DAKUTEN_BASES
            .iter()
            .find(|(_, bases)| bases.contains(plain))
            .map_or_else(|| kana.row.clone(), |(name, _)| (*name).to_owned()),
        _ => kana.row.clone(),
    }
}

/// Pairs of kana that learners often mix up, besides a plain kana and its marked form.
const COMMON_PAIRS: [(&str, &str); 5] = [
    ("た", "だ"),
    ("す", "そ"),
    ("つ", "ち"),
    ("ぬ", "る"),
    ("に", "り"),
];

/// Whether `a` and `b` are a pair worth showing side by side: one of the usual look- or
/// sound-alikes (た/だ, す/そ, つ/ち, ぬ/る, に/り), or a plain kana and its marked form (さ/ざ,
/// か/が), in either order.
pub fn is_common_pair(a: &str, b: &str) -> bool {
    COMMON_PAIRS
        .iter()
        .any(|&(x, y)| (a == x && b == y) || (a == y && b == x))
        || is_marked_pair(a, b)
}

/// A mix-up heard this many times is worth a contrast step, whatever the pair.
pub const ANY_PAIR_AFTER: u32 = 3;

/// Whether a mix-up of `a` and `b` heard `count` times deserves a side-by-side step: a usual pair
/// (see [`is_common_pair`]) as soon as it is notable, any other pair once it was heard
/// [`ANY_PAIR_AFTER`] times.
pub fn worth_contrast(a: &str, b: &str, count: u32) -> bool {
    is_common_pair(a, b) || count >= ANY_PAIR_AFTER
}

/// The order a learner meets the rows in, for "what comes next".
const SEQUENCE: [&str; 17] = [
    "vowels",
    "k",
    "s",
    "t",
    "n",
    "h",
    "m",
    "y",
    "r",
    "w",
    "n-solo",
    "dakuten-k",
    "dakuten-s",
    "dakuten-t",
    "dakuten-h",
    "handakuten",
    "yoon",
];

/// The row that follows `name` in teaching order (the whole dakuten row is followed by the
/// handakuten kana).
pub fn next_after(name: &str) -> Option<&'static str> {
    let name = if name == "dakuten" { "dakuten-h" } else { name };
    let at = SEQUENCE.iter().position(|r| *r == name)?;
    SEQUENCE.get(at + 1).copied()
}

/// The consonant letter of a dakuten group and what it becomes: `("K", "G")`.
fn sound_change(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "dakuten-k" => ("K", "G"),
        "dakuten-s" => ("S", "Z"),
        "dakuten-t" => ("T", "D"),
        "dakuten-h" => ("H", "B"),
        "handakuten" => ("H", "P"),
        _ => return None,
    })
}

/// How a row is named in a card footer and in "That's the ... set": `K row`, `K row → G`.
pub fn title(name: &str) -> String {
    match sound_change(name) {
        Some((from, to)) => format!("{from} row \u{2192} {to}"),
        None => match name {
            "vowels" => "Vowels".to_owned(),
            "n-solo" => "N".to_owned(),
            "dakuten" => "Dakuten".to_owned(),
            "yoon" => "Yoon".to_owned(),
            other => format!("{} row", other.to_uppercase()),
        },
    }
}

/// How a row is named when it is spoken: `K-to-G set`, `K row`.
pub fn spoken_set(name: &str) -> String {
    match sound_change(name) {
        Some((from, to)) => format!("{from}-to-{to}"),
        None => title(name),
    }
}

/// How a row is offered as the next one: `S to Z`, `the T row`.
pub fn spoken_next(name: &str) -> String {
    match sound_change(name) {
        Some((from, to)) => format!("{from} to {to}"),
        None => format!("the {}", title(name)),
    }
}

/// The rule line a marked kana is taught with, said before the first pair of its group: the
/// spoken line and a short line for the card (`かきくけこ → がぎぐげご`). The kana are said as
/// kana, never as letters.
pub fn rule_for(marked: &str) -> Option<(String, String)> {
    let (_, circle) = plain_of(marked)?;
    let at = MARKED.chars().position(|m| m.to_string() == marked)?;
    let start = at / 5 * 5;
    let first = |text: &str| text.chars().nth(start);
    let (from, to) = (first(PLAIN)?, first(MARKED)?);
    let take = |text: &str| text.chars().skip(start).take(5).collect::<String>();
    let short = format!("{} \u{2192} {}", take(PLAIN), take(MARKED));
    let spoken = if circle {
        format!("A small circle at the top right turns 「{from}」 into 「{to}」.")
    } else {
        format!(
            "Two small marks at the top right make a softer, buzzing sound. 「{from}」 becomes 「{to}」."
        )
    };
    Some((spoken, short))
}

/// A note for the kana whose marked form is a trap: じ, ぢ and づ. `twin_known`: the learner has
/// met the kana it sounds like (じ for ぢ, ず for づ), so it may be named.
pub fn special_note(marked: &str, twin_known: bool) -> Option<&'static str> {
    match (marked, twin_known) {
        ("じ", _) => Some("It is said like the J in jam."),
        ("ぢ", true) => Some("It sounds just like 「じ」, and it is rare."),
        ("づ", true) => Some("It sounds just like 「ず」, and it is rare."),
        ("ぢ" | "づ", false) => Some("It is rare."),
        _ => None,
    }
}

/// The kana that sounds exactly like `marked` (じ for ぢ, ず for づ).
pub fn twin_of(marked: &str) -> Option<&'static str> {
    match marked {
        "ぢ" => Some("じ"),
        "づ" => Some("ず"),
        _ => None,
    }
}

/// Whether `kana` belongs to the row `name`.
pub fn in_row(name: &str, kana: &Kana) -> bool {
    if let Some((_, bases)) = DAKUTEN_BASES.iter().find(|(group, _)| *group == name) {
        return kana.row == "dakuten" && base_of(&kana.char).is_some_and(|b| bases.contains(b));
    }
    kana.row == name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn members(name: &str) -> String {
        crate::content::pack()
            .hiragana()
            .filter(|k| in_row(name, k))
            .map(|k| k.char.as_str())
            .collect()
    }

    #[test]
    fn dakuten_is_split_by_the_plain_kana_it_comes_from() {
        assert_eq!(members("dakuten-k"), "がぎぐげご");
        assert_eq!(members("dakuten-s"), "ざじずぜぞ");
        assert_eq!(members("dakuten-t"), "だぢづでど");
        assert_eq!(members("dakuten-h"), "ばびぶべぼ");
        assert_eq!(members("dakuten").chars().count(), 20);
        assert_eq!(members("handakuten"), "ぱぴぷぺぽ");
    }

    #[test]
    fn marked_kana_know_their_plain_kana_and_group() {
        assert_eq!(plain_of("が"), Some(('か', false)));
        assert_eq!(plain_of("ぽ"), Some(('ほ', true)));
        assert_eq!(plain_of("か"), None);
        assert_eq!(plain_of("がぎ"), None);
        assert!(is_marked_pair("か", "が") && is_marked_pair("が", "か"));
        assert!(!is_marked_pair("た", "す"));
        for (a, b) in [
            ("た", "だ"),
            ("す", "そ"),
            ("つ", "ち"),
            ("ぬ", "る"),
            ("に", "り"),
        ] {
            assert!(is_common_pair(a, b) && is_common_pair(b, a), "{a}{b}");
        }
        assert!(is_common_pair("さ", "ざ") && is_common_pair("が", "か"));
        assert!(!is_common_pair("あ", "い") && !is_common_pair("た", "た"));
        let pack = crate::content::pack();
        let group = |c: &str| group_of(pack.hiragana().find(|k| k.char == c).unwrap());
        assert_eq!(group("が"), "dakuten-k");
        assert_eq!(group("ぢ"), "dakuten-t");
        assert_eq!(group("ぱ"), "handakuten");
        assert_eq!(group("か"), "k");
        // Every kana of a group is in the group it names.
        for kana in pack.hiragana() {
            assert!(in_row(&group_of(kana), kana), "{}", kana.char);
        }
    }

    #[test]
    fn each_marked_group_has_a_rule_and_the_rows_have_names() {
        let (spoken, short) = rule_for("が").unwrap();
        assert_eq!(
            spoken,
            "Two small marks at the top right make a softer, buzzing sound. 「か」 becomes 「が」."
        );
        assert_eq!(short, "かきくけこ \u{2192} がぎぐげご");
        assert!(
            rule_for("ぞ")
                .unwrap()
                .0
                .ends_with("「さ」 becomes 「ざ」.")
        );
        assert!(
            rule_for("ど")
                .unwrap()
                .0
                .ends_with("「た」 becomes 「だ」.")
        );
        assert!(
            rule_for("ぼ")
                .unwrap()
                .0
                .ends_with("「は」 becomes 「ば」.")
        );
        assert_eq!(
            rule_for("ぱ").unwrap().0,
            "A small circle at the top right turns 「は」 into 「ぱ」."
        );
        assert_eq!(rule_for("ぷ").unwrap().1, "はひふへほ \u{2192} ぱぴぷぺぽ");
        // The rule is never spelled in Latin letters, which the voice would read as letters.
        for kana in ["が", "ざ", "だ", "ば", "ぱ"] {
            let spoken = rule_for(kana).unwrap().0;
            assert!(
                !spoken.contains(" K ") && !spoken.contains("becomes G"),
                "{spoken}"
            );
        }
        assert!(rule_for("か").is_none());
        // The rare ones name their twin only once it has been met.
        assert_eq!(special_note("ぢ", false), Some("It is rare."));
        assert!(special_note("ぢ", true).unwrap().contains("「じ」"));
        assert_eq!(twin_of("づ"), Some("ず"));
        assert!(special_note("が", true).is_none());
        assert_eq!(title("dakuten-k"), "K row \u{2192} G");
        assert_eq!(title("k"), "K row");
        assert_eq!(spoken_set("dakuten-k"), "K-to-G");
        assert_eq!(spoken_next("dakuten-s"), "S to Z");
        assert_eq!(spoken_next("t"), "the T row");
        assert_eq!(next_after("dakuten-k"), Some("dakuten-s"));
        assert_eq!(next_after("yoon"), None);
        assert_eq!(next_after("dakuten"), Some("handakuten"));
    }

    #[test]
    fn every_row_name_has_kana_and_the_rest_is_not_a_row() {
        for name in ROW_NAMES {
            assert!(is_row(name));
            assert!(!members(name).is_empty(), "{name}");
        }
        assert_eq!(members("vowels"), "あいうえお");
        assert_eq!(members("w"), "わを");
        assert_eq!(members("n-solo"), "ん");
        assert!(members("yoon").starts_with("きゃきゅきょ"));
        assert!(!is_row("kanji") && !is_row(""));
    }

    #[test]
    fn any_pair_heard_three_times_is_worth_a_contrast() {
        // Usual pairs count at once; others only once they became a habit.
        assert!(worth_contrast("た", "だ", 1));
        assert!(!worth_contrast("ぬ", "め", 2));
        assert!(worth_contrast("ぬ", "め", ANY_PAIR_AFTER));
        assert!(worth_contrast("が", "あ", 3));
        assert!(!worth_contrast("が", "あ", 2));
    }
}
