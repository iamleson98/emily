//! Short English tips on how to make a sound, said on the learner's second miss of an item.
//!
//! "That sounded like 「あ」, not 「が」" says what was heard; a tip says how to fix it. The table
//! is static and small: the mix-ups that came up most in real practice (が said as あ, ぎ as い,
//! り as い, ゆ as う, ず as じゅ, つ, the ら row, the glide of きゃ, ぱ against ば), then a tip
//! for a whole row or kind of fault as a fallback. Japanese in 「」 is spoken by the Japanese voice.

use crate::score::Fault;

/// Tips for one target kana said as one other kana: (target, said, tip).
const PAIRS: [(&str, &str, &str); 16] = [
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

/// The tip for the kana `target` heard as `said`: the exact pair, then voicing, then the kana.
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
        .or_else(|| row_tip(target))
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

/// A tip for a whole row of marked kana, when nothing finer is known.
fn row_tip(target: &str) -> Option<String> {
    let c = target.chars().next()?;
    if G_ROW.contains(c) {
        return Some("Start with a soft G at the back of your throat.".to_owned());
    }
    if P_ROW.contains(c) {
        return Some("It's a P: a small puff of air.".to_owned());
    }
    None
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
        assert_eq!(tip("あ", &said("え")), None);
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
        }
    }
}
