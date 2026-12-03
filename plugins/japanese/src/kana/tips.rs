//! Short English tips on how to make a sound, said on the learner's second miss of an item.
//!
//! "That sounded like 「あ」, not 「が」" says what was heard; a tip says how to fix it. The table
//! is static and small: the mix-ups that came up most in real practice (が said as あ, ぎ as い,
//! り as い, ゆ as う, ず as じゅ, つ, the ら row, the glide of きゃ, ぱ against ば), then a tip
//! for a whole row or kind of fault as a fallback. Japanese in 「」 is spoken by the Japanese voice.

use crate::romaji;
use crate::score::Fault;

/// Tips for one target kana said as one other kana: (target, said, tip).
const PAIRS: [(&str, &str, &str); 19] = [
    (
        "が",
        "あ",
        "Start with a soft G at the back of your throat, like the g in \"go\".",
    ),
    (
        "ぎ",
        "い",
        "Start with a G, like in \"green\", then \"ee\".",
    ),
    (
        "ぐ",
        "う",
        "Start with a G, like in \"good\", then a short \"oo\".",
    ),
    ("げ", "え", "Start with a G, like the g in \"get\"."),
    ("ご", "お", "Start with a G, like the g in \"go\"."),
    (
        "り",
        "い",
        "Touch the tip of your tongue once on the roof of your mouth before the \"ee\".",
    ),
    (
        "ゆ",
        "う",
        "Start with a Y, like in \"you\". Don't drop it.",
    ),
    (
        "や",
        "あ",
        "Start with a Y, like in \"yes\". Don't drop it.",
    ),
    (
        "よ",
        "お",
        "Start with a Y, like in \"yo-yo\". Don't drop it.",
    ),
    (
        "ず",
        "じゅ",
        "It's a plain Z and a short \"oo\". No J, no \"y\".",
    ),
    (
        "づ",
        "じゅ",
        "It's a plain Z and a short \"oo\". No J, no \"y\".",
    ),
    (
        "つ",
        "す",
        "Say T and S together, like the ts in \"cats\", then a short \"oo\".",
    ),
    (
        "つ",
        "ちゅ",
        "Say T and S together, like the ts in \"cats\". No \"ch\".",
    ),
    (
        "ふ",
        "ほ",
        "Blow softly between your lips, like blowing out a candle, then a short \"oo\".",
    ),
    (
        "す",
        "し",
        "It's a plain S, like in \"sue\", then a short \"oo\". No \"sh\".",
    ),
    ("そ", "し", "It's a plain S, like in \"so\". No \"sh\"."),
    (
        "つ",
        "ち",
        "Say T and S together, like the ts in \"cats\", then a short \"oo\". No \"ch\".",
    ),
    ("し", "ひ", "Say \"sh\", like in \"she\"."),
    (
        "ひ",
        "し",
        "Breathe out softly with your tongue high, like a soft \"hee\".",
    ),
];

/// Tips for a target kana whatever was said instead: (kana, tip).
const TARGETS: [(&str, &str); 12] = [
    (
        "ら",
        "Tap the tip of your tongue once on the roof of your mouth. It's not an English R or L.",
    ),
    (
        "り",
        "Tap the tip of your tongue once on the roof of your mouth. It's not an English R or L.",
    ),
    (
        "る",
        "Tap the tip of your tongue once on the roof of your mouth. It's not an English R or L.",
    ),
    (
        "れ",
        "Tap the tip of your tongue once on the roof of your mouth. It's not an English R or L.",
    ),
    (
        "ろ",
        "Tap the tip of your tongue once on the roof of your mouth. It's not an English R or L.",
    ),
    (
        "つ",
        "Say T and S together, like the ts in \"cats\", then a short \"oo\".",
    ),
    (
        "ふ",
        "Blow softly between your lips, like blowing out a candle. It's not an English F.",
    ),
    ("ず", "It's a plain Z and a short \"oo\"."),
    ("じ", "Say it like the j in \"jam\"."),
    ("ち", "Say it like the ch in \"cheese\"."),
    ("し", "Say \"sh\", like in \"she\"."),
    (
        "ん",
        "Give it its own beat, with your tongue or lips closing a little.",
    ),
];

/// The marked kana rows and the plain kana they come from, for the voicing tips.
const G_ROW: &str = "がぎぐげご";
const P_ROW: &str = "ぱぴぷぺぽ";
const B_ROW: &str = "ばびぶべぼ";
const VOICED: &str = "がぎぐげござじずぜぞだぢづでど";
const UNVOICED: &str = "かきくけこさしすせそたちつてと";
/// The M and N rows, for the row tips.
const M_ROW: &str = "まみむめも";
const N_ROW: &str = "なにぬねの";

/// The tip for the kana `target` said wrongly as `fault` says, if there is one.
pub fn tip(target: &str, fault: &Fault) -> Option<String> {
    let text = match fault {
        Fault::Sound(said) => sound_tip(target, said)?,
        Fault::Split(_) => "Say it as one smooth sound: slide straight from the first sound into \
                            the vowel, with no gap."
            .to_owned(),
        Fault::MissingPause => {
            "The little 「っ」 is a short silent stop: close your mouth for one \
                                beat before the next sound."
                .to_owned()
        }
        Fault::ExtraPause => "Say it in one smooth go, with no stop.".to_owned(),
        Fault::TooShort => "Hold it for two beats, like \"ee\" in \"see\" said slowly.".to_owned(),
        Fault::TooLong => "Keep it to one short beat.".to_owned(),
        Fault::MissingN => {
            "The 「ん」 is a beat of its own. Hum it before the next sound.".to_owned()
        }
    };
    Some(text)
}

/// The tip for the kana `target` heard as `said`: the exact pair, then voicing, then the kana,
/// then its row, then the vowel it should end on.
fn sound_tip(target: &str, said: &str) -> Option<String> {
    let exact = PAIRS
        .iter()
        .find(|(t, s, _)| *t == target && *s == said)
        .map(|(_, _, tip)| (*tip).to_owned());
    exact
        .or_else(|| voicing_tip(target, said))
        .or_else(|| {
            TARGETS
                .iter()
                .find(|(t, _)| *t == target)
                .map(|(_, tip)| (*tip).to_owned())
        })
        .or_else(|| row_tip(target, said))
        .or_else(|| vowel_tip(target, said))
}

/// A tip for a mix-up between a sound and its voiced or breathy partner (か/が, ぱ/ば).
fn voicing_tip(target: &str, said: &str) -> Option<String> {
    let first = |text: &str| text.chars().next();
    let (t, s) = (first(target)?, first(said)?);
    let in_row = |row: &str, c: char| row.contains(c);
    if in_row(P_ROW, t) && in_row(B_ROW, s) {
        return Some("It's a P: a small puff of air, with no buzz in your throat.".to_owned());
    }
    if in_row(B_ROW, t) && in_row(P_ROW, s) {
        return Some("It's a B: your throat buzzes. Touch it and feel it.".to_owned());
    }
    if VOICED.contains(t) && UNVOICED.contains(s) {
        return Some("It's a buzzing sound: touch your throat and feel it buzz.".to_owned());
    }
    if UNVOICED.contains(t) && VOICED.contains(s) {
        return Some("It's a soft sound: your throat stays quiet.".to_owned());
    }
    None
}

/// A tip for a whole row, when nothing finer is known. The M and N rows only speak when the
/// wrong sound is outside the row (み heard as び).
fn row_tip(target: &str, said: &str) -> Option<String> {
    let c = target.chars().next()?;
    let outside = |row: &str| !said.chars().next().is_some_and(|s| row.contains(s));
    if G_ROW.contains(c) {
        return Some("Start with a soft G at the back of your throat.".to_owned());
    }
    if P_ROW.contains(c) {
        return Some("It's a P: a small puff of air.".to_owned());
    }
    if M_ROW.contains(c) && outside(M_ROW) {
        return Some("It's an M: close your lips and hum through your nose, then open.".to_owned());
    }
    if N_ROW.contains(c) && outside(N_ROW) {
        return Some(
            "It's an N: press your tongue behind your top teeth and hum through your nose."
                .to_owned(),
        );
    }
    None
}

/// The last resort: the two sounds end on different vowels, so say how the target's vowel goes.
fn vowel_tip(target: &str, said: &str) -> Option<String> {
    let last = |text: &str| romaji::to_romaji(text).chars().last();
    let vowel = last(target)?;
    if last(said) == Some(vowel) {
        return None;
    }
    let tip = match vowel {
        'a' => "End with a wide open \"ah\", like in \"father\".",
        'i' => "End with \"ee\", like in \"see\".",
        'u' => "End with a short \"oo\", lips relaxed, not rounded.",
        'e' => "End with \"eh\", like in \"bed\".",
        'o' => "End with a short \"oh\", lips a little rounded.",
        _ => return None,
    };
    Some(tip.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(kana: &str) -> Fault {
        Fault::Sound(kana.to_owned())
    }

    #[test]
    fn the_confusions_seen_most_in_practice_have_a_tip_that_says_how_to_fix_them() {
        for (target, heard, word) in [
            ("が", "あ", "G"),
            ("ぎ", "い", "G"),
            ("り", "い", "tongue"),
            ("ゆ", "う", "Y"),
            ("ず", "じゅ", "Z"),
            ("つ", "す", "ts"),
        ] {
            let tip = tip(target, &said(heard)).unwrap_or_default();
            assert!(tip.contains(word), "{target}>{heard}: {tip}");
        }
    }

    #[test]
    fn a_row_a_voicing_pair_and_a_kind_of_fault_have_a_fallback() {
        // The ら row: any wrong sound gets the tap.
        for kana in ["ら", "る", "れ", "ろ"] {
            assert!(tip(kana, &said("だ")).unwrap().contains("Tap"), "{kana}");
        }
        assert!(tip("ぱ", &said("ば")).unwrap().contains("puff"));
        assert!(tip("ば", &said("ぱ")).unwrap().contains("buzz"));
        assert!(tip("だ", &said("た")).unwrap().contains("buzzing"));
        assert!(tip("か", &said("が")).unwrap().contains("soft sound"));
        assert!(
            tip("きゃ", &Fault::Split("きや".into()))
                .unwrap()
                .contains("one smooth")
        );
        assert!(
            tip("っ", &Fault::MissingPause)
                .unwrap()
                .contains("silent stop")
        );
        assert!(tip("ー", &Fault::TooShort).unwrap().contains("two beats"));
        // A pair with nothing to say stays silent.
        assert_eq!(tip("か", &said("さ")), None);
    }

    #[test]
    fn the_s_and_ts_pairs_the_m_and_n_rows_and_the_vowels_have_a_tip() {
        for (target, heard, word) in [
            ("す", "し", "sue"),
            ("そ", "し", "so"),
            ("つ", "ち", "cats"),
            // The M and N rows speak when the wrong sound is outside the row, not inside it.
            ("み", "び", "hum"),
            ("も", "ぬ", "hum"),
            ("の", "ど", "hum"),
            // The last resort: the vowel the target ends on.
            ("か", "き", "father"),
            ("さ", "す", "father"),
            ("き", "か", "see"),
            ("く", "け", "oo"),
            ("て", "と", "bed"),
            ("こ", "け", "oh"),
            // Inside the row, only the vowel is different.
            ("も", "ま", "oh"),
        ] {
            let tip = tip(target, &said(heard)).unwrap_or_default();
            assert!(tip.contains(word), "{target}>{heard}: {tip}");
        }
        assert!(tip("な", &said("に")).is_none_or(|t| !t.contains("hum")));
        assert!(tip("ま", &said("み")).is_none_or(|t| !t.contains("hum")));
        // The eight pairs of the paired voice check all have a tip.
        for (target, heard) in [
            ("す", "し"),
            ("そ", "し"),
            ("つ", "ち"),
            ("み", "び"),
            ("と", "ど"),
            ("が", "あ"),
            ("た", "だ"),
            ("の", "ど"),
        ] {
            assert!(tip(target, &said(heard)).is_some(), "{target}>{heard}");
        }
    }

    #[test]
    fn every_tip_is_short_english() {
        let all = PAIRS
            .iter()
            .map(|(_, _, tip)| *tip)
            .chain(TARGETS.iter().map(|(_, tip)| *tip));
        for tip in all {
            assert!(tip.chars().count() <= 100, "{tip}");
            assert!(tip.ends_with('.'), "{tip}");
            assert!(tip.is_ascii() || tip.contains('「'), "{tip}");
        }
        // The fallback tips too: every kana pair that has one keeps it short.
        for (target, heard) in [("み", "び"), ("の", "ど"), ("か", "き"), ("こ", "け")] {
            let tip = tip(target, &said(heard)).unwrap();
            assert!(tip.chars().count() <= 100 && tip.is_ascii(), "{tip}");
        }
    }
}
