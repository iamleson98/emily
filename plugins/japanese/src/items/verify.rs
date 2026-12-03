//! Checking the reading of an item. The model writes the reading, but it is the scorer's target,
//! so it is never taken on trust alone. Two sources can confirm it:
//!
//! 1. the text itself, when it is all kana;
//! 2. the voice's dictionary (Open JTalk, behind [`Analyzer`]).
//!
//! The model's reading is what is taught. When the voice's dictionary agrees with it by sound
//! ([`same_sound`]: long-vowel spellings, は/わ, へ/え, を/お and づ/ず do not count as a
//! difference) it is [`Trust::Verified`]. When the voice reads the text another way both are
//! right: the model's is taught, the voice's is kept as `alt` and accepted when grading, and the
//! model is told. Text that is all kana is its own source and wins over a wrong reading. With no
//! source at all the reading is kept but [`Trust::Unverified`]: practised, never recorded.

use super::Trust;
use crate::reading::{self, Analysis, Analyzer};
use crate::romaji;

/// What checking an item found.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    /// The reading to teach and score, in hiragana.
    pub kana: String,
    /// The voice's reading, when it is another one: accepted too.
    pub alt: Option<String>,
    /// Whether a source confirmed it.
    pub trust: Trust,
    /// The expected pitch of each mora, when it is one phrase worth checking.
    pub tones: Option<Vec<bool>>,
    /// What the model should be told: its reading was replaced.
    pub note: Option<String>,
}

/// Check the reading `given` (if any) of `text`. `Err` says what to fix: no reading could be
/// found at all.
pub fn verify(analyzer: &dyn Analyzer, text: &str, given: Option<&str>) -> Result<Checked, String> {
    let given = given.map(romaji::hiragana).filter(|r| romaji::is_kana(r));
    let analysis = analyzer
        .analyze(text)
        .ok()
        .filter(|a| !a.phrases.is_empty());
    let (kana, alt, trust, note) = if romaji::is_kana(text) {
        let own = romaji::hiragana(text);
        let note = replaced(text, given.as_deref(), &own);
        (own, None, Trust::Verified, note)
    } else {
        match (given, &analysis) {
            (Some(given), Some(found)) => {
                let voiced = voiced_reading(found);
                if same_sound(&given, &voiced) {
                    (given, None, Trust::Verified, None)
                } else {
                    let note = format!(
                        "{text}: you wrote {given}, the dictionary reads {voiced}; teaching yours, \
                         accepting both. Resend it if yours was a slip"
                    );
                    (given, Some(voiced), Trust::Verified, Some(note))
                }
            }
            (None, Some(found)) => (voiced_reading(found), None, Trust::Verified, None),
            (Some(given), None) => (given, None, Trust::Unverified, None),
            (None, None) => {
                return Err(format!("no reading for 「{text}」: add `r`"));
            }
        }
    };
    let tones = analysis
        .as_ref()
        .and_then(|found| reading::tones_for(found, &kana));
    Ok(Checked {
        kana,
        alt,
        trust,
        tones,
        note,
    })
}

/// Whether the voice's dictionary reads `text` as `kana` (by sound, see [`same_sound`]): a reading
/// worked out by rule is only used when the dictionary agrees with it.
pub fn confirms(analyzer: &dyn Analyzer, text: &str, kana: &str) -> bool {
    analyzer
        .analyze(text)
        .ok()
        .filter(|found| !found.phrases.is_empty())
        .is_some_and(|found| same_sound(&voiced_reading(&found), kana))
}

/// Whether the reading `whole` has the sounds of `part` in it (the word of a blank in its
/// sentence).
pub fn contains_sound(whole: &str, part: &str) -> bool {
    sound(whole).contains(&sound(part))
}

/// "食べる: reading set to たべる", when the model gave another one.
fn replaced(text: &str, given: Option<&str>, found: &str) -> Option<String> {
    given
        .filter(|given| !same_sound(given, found))
        .map(|_| format!("{text}: reading set to {found}"))
}

/// The reading the voice's dictionary found, as kana that can be scored: moras in hiragana,
/// with a long mark after a hiragana mora spelled with its vowel (せんせー is せんせい).
fn voiced_reading(analysis: &Analysis) -> String {
    let moras: String = analysis
        .phrases
        .iter()
        .flat_map(|p| p.moras.iter())
        .map(|m| romaji::hiragana(m))
        .collect();
    spell_long_marks(&moras)
}

/// `ー` after a hiragana mora spelled with the vowel it holds: あ段 あ, い段 い, う段 う, え段 い,
/// お段 う (せんせー is せんせい, おとーさん is おとうさん). Katakana words keep the mark.
fn spell_long_marks(kana: &str) -> String {
    let mut out = String::new();
    let mut hiragana = false;
    for c in kana.chars() {
        let spelled = (c == 'ー' && hiragana)
            .then(|| out.chars().last().and_then(long_vowel))
            .flatten();
        match spelled {
            Some(vowel) => out.push(vowel),
            None => out.push(c),
        }
        hiragana = ('ぁ'..='ゖ').contains(&c);
    }
    out
}

/// The kana that spells the long vowel after `previous`.
fn long_vowel(previous: char) -> Option<char> {
    let vowel = romaji::to_romaji(&previous.to_string()).chars().last()?;
    match vowel {
        'a' => Some('あ'),
        'i' | 'e' => Some('い'),
        'u' | 'o' => Some('う'),
        _ => None,
    }
}

/// Whether two readings sound the same: long vowels written either way, the particles は, へ,
/// を, and づ/ぢ count as ず/じ.
pub fn same_sound(a: &str, b: &str) -> bool {
    sound(a) == sound(b)
}

/// The sound of a reading, written so that spelling variants are equal.
fn sound(kana: &str) -> String {
    let plain: String = romaji::hiragana(kana)
        .chars()
        .filter(|c| !c.is_whitespace() && !"、。・".contains(*c))
        .map(|c| match c {
            'は' => 'わ',
            'へ' => 'え',
            'を' => 'お',
            'づ' => 'ず',
            'ぢ' => 'じ',
            other => other,
        })
        .collect();
    romaji::to_romaji(&plain)
        .replace("ou", "oo")
        .replace("ei", "ee")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reading::fake::Fake;

    fn check(text: &str, given: Option<&str>) -> Result<Checked, String> {
        verify(&Fake, text, given)
    }

    #[test]
    fn a_reading_that_the_voice_agrees_with_is_verified_as_given() {
        let found = check("雨", Some("あめ")).unwrap();
        assert_eq!(
            (found.kana.as_str(), found.trust),
            ("あめ", Trust::Verified)
        );
        assert_eq!(found.note, None);
        assert_eq!(found.tones, Some(vec![true, false]));
    }

    #[test]
    fn long_vowels_particles_and_the_dzu_sounds_agree_either_way() {
        assert!(same_sound("せんせい", "せんせー"));
        assert!(same_sound("おとうさん", "おとーさん"));
        assert!(same_sound("こんにちは", "こんにちわ"));
        assert!(same_sound("きょうは", "きょうわ"));
        assert!(same_sound("ひとづま", "ひとずま"));
        assert!(!same_sound("はし", "ひし"));
        let found = check("先生", Some("せんせい")).unwrap();
        assert_eq!(found.kana, "せんせい");
        assert_eq!(found.trust, Trust::Verified);
        assert_eq!(found.note, None);
    }

    #[test]
    fn a_reading_the_voice_disagrees_with_is_taught_and_the_voices_is_accepted_too() {
        let found = check("日本", Some("にほん")).unwrap();
        assert_eq!(found.kana, "にほん");
        assert_eq!(found.alt.as_deref(), Some("にっぽん"));
        assert_eq!(found.trust, Trust::Verified);
        assert_eq!(
            found.note.as_deref(),
            Some(
                "日本: you wrote にほん, the dictionary reads にっぽん; teaching yours, accepting both. Resend it if yours was a slip"
            )
        );
        let found = check("橋", Some("はなし")).unwrap();
        assert_eq!(
            (found.kana.as_str(), found.alt.as_deref()),
            ("はなし", Some("はし"))
        );
        assert_eq!(check("橋", Some("はし")).unwrap().alt, None);
    }

    #[test]
    fn with_no_reading_given_the_voices_is_used_and_long_marks_are_spelled() {
        assert_eq!(check("名前", None).unwrap().kana, "なまえ");
        assert_eq!(check("先生", None).unwrap().kana, "せんせい");
        // Katakana words keep the mark.
        assert_eq!(check("コーヒー", None).unwrap().kana, "こーひー");
    }

    #[test]
    fn all_kana_text_is_its_own_source() {
        let found = check("ありがとう", None).unwrap();
        assert_eq!(
            (found.kana.as_str(), found.trust),
            ("ありがとう", Trust::Verified)
        );
        let found = check("パン", Some("ぱん")).unwrap();
        assert_eq!(found.kana, "ぱん");
        assert_eq!(found.note, None);
        // The model's reading is wrong for kana text: the text wins.
        let found = check("あめ", Some("いぬ")).unwrap();
        assert_eq!(found.kana, "あめ");
        assert_eq!(found.note.as_deref(), Some("あめ: reading set to あめ"));
    }

    #[test]
    fn with_no_source_the_given_reading_is_kept_but_unverified() {
        let found = check("謎", Some("なぞ")).unwrap();
        assert_eq!(
            (found.kana.as_str(), found.trust),
            ("なぞ", Trust::Unverified)
        );
        assert_eq!(found.tones, None);
        assert_eq!(
            check("謎", None).unwrap_err(),
            "no reading for 「謎」: add `r`"
        );
        // A reading that is not kana is no reading.
        assert_eq!(
            check("謎", Some("nazo")).unwrap_err(),
            "no reading for 「謎」: add `r`"
        );
    }

    #[test]
    fn without_an_analyzer_at_all_nothing_is_confirmed() {
        struct Silent;
        impl Analyzer for Silent {
            fn analyze(&self, _: &str) -> Result<Analysis, String> {
                Err("no voice".into())
            }
        }
        let found = verify(&Silent, "食べる", Some("たべる")).unwrap();
        assert_eq!(found.trust, Trust::Unverified);
        assert_eq!(
            verify(&Silent, "たべる", None).unwrap().trust,
            Trust::Verified
        );
    }
}
