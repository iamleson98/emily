//! The kana rows a learner can ask for with `start focus=kana row=...`.
//!
//! Most names are the kana table's own rows. The table keeps all twenty dakuten kana in one row, which
//! is too many for one sitting, so the dakuten kana are also split by the plain kana they come
//! from (が is か with two dots): `dakuten-k`, `dakuten-s`, `dakuten-t` and `dakuten-h`.
//!
//! Katakana has the same rows. Inside the tutor a katakana row is its name with `kata-` in front
//! (`kata-k`, `kata-dakuten-s`); a row name with no prefix is hiragana, so everything saved
//! before katakana existed keeps its meaning. The tool takes the plain name and a `script`.
//! Katakana only has one more row, `long`: カー, ミー, ルー, for the long-vowel mark `ー`.

use crate::kana::Kana;
use crate::romaji;

/// Which kana a learner is working on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Script {
    Hiragana,
    Katakana,
}

impl Script {
    /// Parse the tool's `script` (`None` = not said).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "hiragana" => Some(Self::Hiragana),
            "katakana" => Some(Self::Katakana),
            _ => None,
        }
    }

    /// The script a kana kind of the table belongs to.
    pub fn of_kana(kana: &Kana) -> Self {
        if kana.kind == "katakana" {
            Self::Katakana
        } else {
            Self::Hiragana
        }
    }

    /// The script a row name belongs to.
    pub fn of_row(name: &str) -> Self {
        if name.starts_with(KATA) {
            Self::Katakana
        } else {
            Self::Hiragana
        }
    }
}

/// What a katakana row name starts with.
const KATA: &str = "kata-";

/// The name of the row `plain` (as the tool names it) in `script`.
pub fn named(plain: &str, script: Script) -> String {
    match script {
        Script::Hiragana => plain.to_owned(),
        Script::Katakana => format!("{KATA}{plain}"),
    }
}

/// The row name without its script.
fn bare(name: &str) -> &str {
    name.strip_prefix(KATA).unwrap_or(name)
}

/// Every name the tool accepts for `row`, in the order a learner meets them. `long` is katakana
/// only.
pub const ROW_NAMES: [&str; 19] = [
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
    "long",
];

/// The plain kana each dakuten group starts from.
const DAKUTEN_BASES: [(&str, &str); 4] = [
    ("dakuten-k", "かきくけこ"),
    ("dakuten-s", "さしすせそ"),
    ("dakuten-t", "たちつてと"),
    ("dakuten-h", "はひふへほ"),
];

/// Whether `name` is a row (`k`, `kata-k`). `long` has no hiragana.
pub fn is_row(name: &str) -> bool {
    ROW_NAMES.contains(&bare(name)) && (bare(name) != "long" || name.starts_with(KATA))
}

/// The plain kana a dakuten kana comes from: the one just before it in Unicode (が after か),
/// in hiragana whichever script `voiced` is in.
fn base_of(voiced: &str) -> Option<char> {
    let mut chars = voiced.chars();
    let c = chars.next().filter(|_| chars.next().is_none())?;
    char::from_u32(u32::from(romaji::to_hiragana(c)).checked_sub(1)?)
}

/// The plain kana and the marked kana made from it (dakuten, then handakuten), position by
/// position.
const PLAIN: &str = "かきくけこさしすせそたちつてとはひふへほはひふへほ";
const MARKED: &str = "がぎぐげござじずぜぞだぢづでどばびぶべぼぱぴぷぺぽ";

/// The plain kana a marked kana (が, ぱ) is made from, in the same script, and whether the mark
/// is the small circle.
pub fn plain_of(marked: &str) -> Option<(char, bool)> {
    let mut chars = marked.chars();
    let c = chars.next().filter(|_| chars.next().is_none())?;
    let at = MARKED.chars().position(|m| m == romaji::to_hiragana(c))?;
    let plain = PLAIN.chars().nth(at)?;
    let plain = if romaji::is_katakana(c) {
        romaji::to_katakana(plain)
    } else {
        plain
    };
    Some((plain, at >= 20))
}

/// Whether `a` and `b` are a plain kana and its marked form, in either order (か and が).
pub fn is_marked_pair(a: &str, b: &str) -> bool {
    let from =
        |marked: &str, plain: &str| plain_of(marked).is_some_and(|(p, _)| p.to_string() == plain);
    from(a, b) || from(b, a)
}

/// The finest row name `kana` belongs to: `dakuten-k` for が, `handakuten` for ぱ, else its table
/// row.
pub fn group_of(kana: &Kana) -> String {
    let script = Script::of_kana(kana);
    let plain = plain_of(&kana.char).map(|(c, circle)| (romaji::to_hiragana(c), circle));
    let name = match (kana.row.as_str(), plain) {
        ("dakuten", Some((plain, false))) => DAKUTEN_BASES
            .iter()
            .find(|(_, bases)| bases.contains(plain))
            .map_or(kana.row.as_str(), |(name, _)| name),
        _ => kana.row.as_str(),
    };
    named(name, script)
}

/// Pairs of kana that learners often mix up, besides a plain kana and its marked form. The
/// katakana ones are the same sounds (タ/ダ ...) and the look-alikes: シ/ツ, ソ/ン and シ/ン, ク/ケ
/// and タ, ウ/ワ/フ, ヌ/ス.
const COMMON_PAIRS: [(&str, &str); 21] = [
    ("た", "だ"),
    ("す", "そ"),
    ("つ", "ち"),
    ("ぬ", "る"),
    ("に", "り"),
    ("タ", "ダ"),
    ("ス", "ソ"),
    ("ツ", "チ"),
    ("ヌ", "ル"),
    ("ニ", "リ"),
    ("シ", "ツ"),
    ("ソ", "ン"),
    ("シ", "ン"),
    ("ソ", "ツ"),
    ("ク", "ケ"),
    ("ク", "タ"),
    ("ケ", "タ"),
    ("ウ", "ワ"),
    ("ウ", "フ"),
    ("ワ", "フ"),
    ("ヌ", "ス"),
];

/// Whether `a` and `b` are a pair worth showing side by side: one of the usual look- or
/// sound-alikes (た/だ, す/そ, つ/ち, ぬ/る, に/り, and for katakana シ/ツ, ソ/ン, ク/ケ/タ, ウ/ワ/フ,
/// ヌ/ス), or a plain kana and its marked form (さ/ざ, か/が), in either order.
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

/// The order a learner meets the rows in, for "what comes next": hiragana, then katakana.
const SEQUENCE: [&str; 35] = [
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
    "kata-vowels",
    "kata-k",
    "kata-s",
    "kata-t",
    "kata-n",
    "kata-h",
    "kata-m",
    "kata-y",
    "kata-r",
    "kata-w",
    "kata-n-solo",
    "kata-long",
    "kata-dakuten-k",
    "kata-dakuten-s",
    "kata-dakuten-t",
    "kata-dakuten-h",
    "kata-handakuten",
    "kata-yoon",
];

/// Every row in the order a learner meets them: hiragana, then katakana.
pub fn sequence() -> &'static [&'static str] {
    &SEQUENCE
}

/// Whether `name` is a katakana row.
pub fn is_katakana_row(name: &str) -> bool {
    Script::of_row(name) == Script::Katakana
}

/// The row that follows `name` in teaching order (the whole dakuten row is followed by the
/// handakuten kana). The last hiragana row is followed by the first katakana row.
pub fn next_after(name: &str) -> Option<&'static str> {
    let name = match name {
        "dakuten" => "dakuten-h",
        "kata-dakuten" => "kata-dakuten-h",
        other => other,
    };
    let at = SEQUENCE.iter().position(|r| *r == name)?;
    SEQUENCE.get(at + 1).copied()
}

/// The consonant letter of a dakuten group and what it becomes: `("K", "G")`.
fn sound_change(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match bare(name) {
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
    let plain = match sound_change(name) {
        Some((from, to)) => format!("{from} row \u{2192} {to}"),
        None => match bare(name) {
            "vowels" => "Vowels".to_owned(),
            "n-solo" => "N".to_owned(),
            "dakuten" => "Dakuten".to_owned(),
            "yoon" => "Yoon".to_owned(),
            "long" => "Long mark".to_owned(),
            other => format!("{} row", other.to_uppercase()),
        },
    };
    match Script::of_row(name) {
        Script::Hiragana => plain,
        Script::Katakana => format!("Katakana {plain}"),
    }
}

/// How a row is named when it is spoken: `K-to-G set`, `K row`.
pub fn spoken_set(name: &str) -> String {
    match (sound_change(name), Script::of_row(name)) {
        (Some((from, to)), Script::Hiragana) => format!("{from}-to-{to}"),
        (Some((from, to)), Script::Katakana) => format!("katakana {from}-to-{to}"),
        (None, Script::Hiragana) => title(name),
        (None, Script::Katakana) => format!("katakana {}", title(bare(name))),
    }
}

/// How a row is offered as the next one: `S to Z`, `the T row`.
pub fn spoken_next(name: &str) -> String {
    match (sound_change(name), Script::of_row(name)) {
        (Some((from, to)), Script::Hiragana) => format!("{from} to {to}"),
        (Some((from, to)), Script::Katakana) => format!("katakana {from} to {to}"),
        (None, Script::Hiragana) => format!("the {}", title(name)),
        (None, Script::Katakana) => match bare(name) {
            "vowels" => "the katakana vowels".to_owned(),
            "long" => "the katakana long mark".to_owned(),
            other => format!("the katakana {}", title(other)),
        },
    }
}

/// The rule line a marked kana is taught with, said before the first pair of its group: the
/// spoken line and a short line for the card (`かきくけこ → がぎぐげご`). The kana are said as
/// kana, never as letters.
pub fn rule_for(marked: &str) -> Option<(String, String)> {
    let (_, circle) = plain_of(marked)?;
    // The rule is written in the script of the kana it is for.
    let script = |text: &str| match marked.chars().next().filter(|c| romaji::is_katakana(*c)) {
        Some(_) => romaji::katakana(text),
        None => text.to_owned(),
    };
    let (plain_all, marked_all) = (script(PLAIN), script(MARKED));
    let at = marked_all.chars().position(|m| m.to_string() == marked)?;
    let start = at / 5 * 5;
    let first = |text: &str| text.chars().nth(start);
    let (from, to) = (first(&plain_all)?, first(&marked_all)?);
    let take = |text: &str| text.chars().skip(start).take(5).collect::<String>();
    let short = format!("{} \u{2192} {}", take(&plain_all), take(&marked_all));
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
        ("じ" | "ジ", _) => Some("It is said like the J in jam."),
        ("ぢ", true) => Some("It sounds just like 「じ」, and it is rare."),
        ("づ", true) => Some("It sounds just like 「ず」, and it is rare."),
        ("ヂ", true) => Some("It sounds just like 「ジ」, and it is rare."),
        ("ヅ", true) => Some("It sounds just like 「ズ」, and it is rare."),
        ("ぢ" | "づ" | "ヂ" | "ヅ", false) => Some("It is rare."),
        _ => None,
    }
}

/// The kana that sounds exactly like `marked` (じ for ぢ, ず for づ).
pub fn twin_of(marked: &str) -> Option<&'static str> {
    match marked {
        "ぢ" => Some("じ"),
        "づ" => Some("ず"),
        "ヂ" => Some("ジ"),
        "ヅ" => Some("ズ"),
        _ => None,
    }
}

/// Whether `kana` belongs to the row `name`.
pub fn in_row(name: &str, kana: &Kana) -> bool {
    if Script::of_row(name) != Script::of_kana(kana) {
        return false;
    }
    let name = bare(name);
    if let Some((_, bases)) = DAKUTEN_BASES.iter().find(|(group, _)| *group == name) {
        return kana.row == "dakuten" && base_of(&kana.char).is_some_and(|b| bases.contains(b));
    }
    kana.row == name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn members(name: &str) -> String {
        crate::kana::table()
            .hiragana()
            .filter(|k| in_row(name, k))
            .map(|k| k.char.as_str())
            .collect()
    }

    fn katakana_members(name: &str) -> String {
        crate::kana::table()
            .kana()
            .filter(|k| in_row(name, k))
            .map(|k| k.char.as_str())
            .collect()
    }

    #[test]
    fn katakana_rows_mirror_the_hiragana_rows_and_never_mix_with_them() {
        assert_eq!(katakana_members("kata-vowels"), "アイウエオ");
        assert_eq!(katakana_members("kata-w"), "ワヲ");
        assert_eq!(katakana_members("kata-dakuten-k"), "ガギグゲゴ");
        assert_eq!(katakana_members("kata-dakuten-t"), "ダヂヅデド");
        assert_eq!(katakana_members("kata-dakuten").chars().count(), 20);
        assert_eq!(katakana_members("kata-handakuten"), "パピプペポ");
        assert!(katakana_members("kata-yoon").starts_with("キャキュキョ"));
        assert_eq!(katakana_members("kata-long"), "カーミールー");
        assert_eq!(members("k"), "かきくけこ");
        assert!(members("long").is_empty());
        // Every kana is in the group it names, whichever script it is in.
        let table = crate::kana::table();
        for kana in table.kana() {
            let group = group_of(kana);
            assert!(in_row(&group, kana), "{}", kana.char);
            assert_eq!(Script::of_row(&group), Script::of_kana(kana));
        }
        let group = |c: &str| group_of(table.kana().find(|k| k.char == c).unwrap());
        assert_eq!(group("ガ"), "kata-dakuten-k");
        assert_eq!(group("ぱ"), "handakuten");
        assert_eq!(group("パ"), "kata-handakuten");
        assert_eq!(group("ア"), "kata-vowels");
        assert_eq!(group("カー"), "kata-long");
        // The rows go on in the script they are in, after the hiragana ones.
        assert_eq!(next_after("kata-vowels"), Some("kata-k"));
        assert_eq!(next_after("kata-n-solo"), Some("kata-long"));
        assert_eq!(next_after("kata-long"), Some("kata-dakuten-k"));
        assert_eq!(next_after("kata-dakuten"), Some("kata-handakuten"));
    }

    #[test]
    fn marked_katakana_have_katakana_rules_pairs_and_notes() {
        assert_eq!(plain_of("ガ"), Some(('カ', false)));
        assert_eq!(plain_of("ポ"), Some(('ホ', true)));
        assert_eq!(plain_of("カ"), None);
        assert!(is_marked_pair("カ", "ガ") && !is_marked_pair("か", "ガ"));
        let (spoken, short) = rule_for("ザ").unwrap();
        assert_eq!(
            spoken,
            "Two small marks at the top right make a softer, buzzing sound. 「サ」 becomes 「ザ」."
        );
        assert_eq!(short, "サシスセソ \u{2192} ザジズゼゾ");
        assert_eq!(
            rule_for("パ").unwrap().0,
            "A small circle at the top right turns 「ハ」 into 「パ」."
        );
        assert_eq!(special_note("ヂ", false), Some("It is rare."));
        assert!(special_note("ヅ", true).unwrap().contains("「ズ」"));
        assert!(special_note("ジ", false).unwrap().contains("jam"));
        assert_eq!(twin_of("ヂ"), Some("ジ"));
        // The look-alikes of katakana are worth a side-by-side step at once.
        for (a, b) in [
            ("シ", "ツ"),
            ("ソ", "ン"),
            ("ク", "ケ"),
            ("ク", "タ"),
            ("ケ", "タ"),
            ("ウ", "ワ"),
            ("ワ", "フ"),
            ("ヌ", "ス"),
            ("タ", "ダ"),
        ] {
            assert!(is_common_pair(a, b) && is_common_pair(b, a), "{a}{b}");
        }
        // A hiragana and a katakana are not a pair.
        assert!(!is_common_pair("し", "ツ") && !worth_contrast("あ", "ア", 1));
        assert_eq!(title("kata-k"), "Katakana K row");
        assert_eq!(title("kata-dakuten-s"), "Katakana S row \u{2192} Z");
        assert_eq!(title("kata-long"), "Katakana Long mark");
        assert_eq!(spoken_set("kata-dakuten-k"), "katakana K-to-G");
        assert_eq!(spoken_set("kata-k"), "katakana K row");
        assert_eq!(spoken_next("kata-dakuten-s"), "katakana S to Z");
        assert_eq!(spoken_next("kata-t"), "the katakana T row");
        assert_eq!(spoken_next("kata-long"), "the katakana long mark");
        assert_eq!(spoken_next("kata-vowels"), "the katakana vowels");
        assert_eq!(Script::parse(" katakana "), Some(Script::Katakana));
        assert_eq!(Script::parse("kanji"), None);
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
        let table = crate::kana::table();
        let group = |c: &str| group_of(table.hiragana().find(|k| k.char == c).unwrap());
        assert_eq!(group("が"), "dakuten-k");
        assert_eq!(group("ぢ"), "dakuten-t");
        assert_eq!(group("ぱ"), "handakuten");
        assert_eq!(group("か"), "k");
        // Every kana of a group is in the group it names.
        for kana in table.hiragana() {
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
        assert_eq!(next_after("yoon"), Some("kata-vowels"));
        assert_eq!(next_after("kata-yoon"), None);
        assert_eq!(next_after("dakuten"), Some("handakuten"));
    }

    #[test]
    fn every_row_name_has_kana_and_the_rest_is_not_a_row() {
        for name in ROW_NAMES.iter().filter(|n| **n != "long") {
            assert!(is_row(name));
            assert!(!members(name).is_empty(), "{name}");
        }
        for name in ROW_NAMES {
            let kata = named(name, Script::Katakana);
            assert!(is_row(&kata), "{kata}");
            assert!(!katakana_members(&kata).is_empty(), "{kata}");
        }
        // The long mark has no hiragana, and the sequence names every row once.
        assert!(!is_row("long") && !is_row("kata-q") && !is_row("kata-"));
        assert_eq!(sequence().len(), 2 * ROW_NAMES.len() - 3);
        assert!(sequence().iter().all(|name| is_row(name)));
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
