//! Hiragana and katakana to Hepburn romaji, for display on the card.
//!
//! Rules: `ち` is `chi`, `つ` `tsu`, `ふ` `fu`, `じ` `ji`, `ん` `n` (`n'` before a vowel or `y`),
//! a small `っ` doubles the next consonant (`っち` is `tchi`), `ー` repeats the previous vowel, and
//! `おう`/`えい` stay as written (`ou`/`ei`). Particles are not special: `は` is `ha`. Anything
//! that is not kana (kanji, spaces, punctuation) is passed through unchanged.

/// Katakana to hiragana (`ー` stays); everything else is unchanged.
pub fn to_hiragana(c: char) -> char {
    match c {
        'ァ'..='ヶ' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
        _ => c,
    }
}

/// Hiragana to katakana (`ー` stays); everything else is unchanged.
pub fn to_katakana(c: char) -> char {
    match c {
        'ぁ'..='ゖ' => char::from_u32(c as u32 + 0x60).unwrap_or(c),
        _ => c,
    }
}

/// Whether `c` is a katakana letter (the long mark `ー` is not).
pub fn is_katakana(c: char) -> bool {
    matches!(c, 'ァ'..='ヶ')
}

/// The text with its hiragana turned into katakana.
pub fn katakana(text: &str) -> String {
    text.chars().map(to_katakana).collect()
}

/// The text with its katakana turned into hiragana.
pub fn hiragana(text: &str) -> String {
    text.chars().map(to_hiragana).collect()
}

/// Whether every character is kana (or the long mark, or whitespace), so the text can be shown as
/// its own reading.
pub fn is_kana(text: &str) -> bool {
    text.chars().all(|c| {
        c.is_whitespace() || matches!(c, 'ぁ'..='ゖ' | 'ァ'..='ヶ' | 'ー' | '、' | '。' | '・')
    })
}

/// The Hepburn romaji of `text`.
pub fn to_romaji(text: &str) -> String {
    let chars: Vec<char> = text.chars().map(to_hiragana).collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            'っ' => {
                if let Some((next, _)) = syllable(&chars, i + 1) {
                    if next.starts_with("ch") {
                        out.push('t');
                    } else if let Some(first) = next.chars().next().filter(|c| !is_vowel(*c)) {
                        out.push(first);
                    }
                }
                i += 1;
            }
            'ん' => {
                let apostrophe = syllable(&chars, i + 1)
                    .is_some_and(|(next, _)| next.starts_with(|c| is_vowel(c) || c == 'y'));
                out.push_str(if apostrophe { "n'" } else { "n" });
                i += 1;
            }
            'ー' => {
                if let Some(last) = out.chars().last().filter(|c| is_vowel(*c)) {
                    out.push(last);
                }
                i += 1;
            }
            _ => match syllable(&chars, i) {
                Some((romaji, used)) => {
                    out.push_str(&romaji);
                    i += used;
                }
                None => {
                    out.push(c);
                    i += 1;
                }
            },
        }
    }
    out
}

fn is_vowel(c: char) -> bool {
    matches!(c, 'a' | 'i' | 'u' | 'e' | 'o')
}

/// The romaji of the kana syllable at `i` (with a following small kana if it makes one) and how
/// many characters it used. `None` for anything that is not a plain kana syllable.
fn syllable(chars: &[char], i: usize) -> Option<(String, usize)> {
    let c = *chars.get(i)?;
    let base = single(c)?;
    if let Some(&small) = chars.get(i + 1) {
        if let Some(vowel) = match small {
            'ゃ' => Some('a'),
            'ゅ' => Some('u'),
            'ょ' => Some('o'),
            _ => None,
        } && "きしちにひみりぎじぢびぴ".contains(c)
        {
            let stem = base.trim_end_matches('i');
            let glide = if matches!(base, "shi" | "chi" | "ji") {
                ""
            } else {
                "y"
            };
            return Some((format!("{stem}{glide}{vowel}"), 2));
        }
        if let Some(foreign) = foreign(c, small) {
            return Some((foreign.to_owned(), 2));
        }
    }
    Some((base.to_owned(), 1))
}

/// Loan-word sounds: `ふぁ` fa, `てぃ` ti, `うぃ` wi, ...
fn foreign(c: char, small: char) -> Option<&'static str> {
    Some(match (c, small) {
        ('ふ', 'ぁ') => "fa",
        ('ふ', 'ぃ') => "fi",
        ('ふ', 'ぇ') => "fe",
        ('ふ', 'ぉ') => "fo",
        ('て', 'ぃ') => "ti",
        ('で', 'ぃ') => "di",
        ('と', 'ぅ') => "tu",
        ('ど', 'ぅ') => "du",
        ('う', 'ぃ') => "wi",
        ('う', 'ぇ') => "we",
        ('う', 'ぉ') => "wo",
        ('じ', 'ぇ') => "je",
        ('し', 'ぇ') => "she",
        ('ち', 'ぇ') => "che",
        ('つ', 'ぁ') => "tsa",
        ('つ', 'ぃ') => "tsi",
        ('つ', 'ぇ') => "tse",
        ('つ', 'ぉ') => "tso",
        ('い', 'ぇ') => "ye",
        ('ゔ', 'ぁ') => "va",
        ('ゔ', 'ぃ') => "vi",
        ('ゔ', 'ぇ') => "ve",
        ('ゔ', 'ぉ') => "vo",
        _ => return None,
    })
}

/// One kana on its own.
fn single(c: char) -> Option<&'static str> {
    Some(match c {
        'あ' | 'ぁ' => "a",
        'い' | 'ぃ' | 'ゐ' => "i",
        'う' | 'ぅ' => "u",
        'え' | 'ぇ' | 'ゑ' => "e",
        'お' | 'ぉ' | 'を' => "o",
        'か' => "ka",
        'き' => "ki",
        'く' => "ku",
        'け' => "ke",
        'こ' => "ko",
        'が' => "ga",
        'ぎ' => "gi",
        'ぐ' => "gu",
        'げ' => "ge",
        'ご' => "go",
        'さ' => "sa",
        'し' => "shi",
        'す' => "su",
        'せ' => "se",
        'そ' => "so",
        'ざ' => "za",
        'じ' | 'ぢ' => "ji",
        'ず' | 'づ' => "zu",
        'ぜ' => "ze",
        'ぞ' => "zo",
        'た' => "ta",
        'ち' => "chi",
        'つ' => "tsu",
        'て' => "te",
        'と' => "to",
        'だ' => "da",
        'で' => "de",
        'ど' => "do",
        'な' => "na",
        'に' => "ni",
        'ぬ' => "nu",
        'ね' => "ne",
        'の' => "no",
        'は' => "ha",
        'ひ' => "hi",
        'ふ' => "fu",
        'へ' => "he",
        'ほ' => "ho",
        'ば' => "ba",
        'び' => "bi",
        'ぶ' => "bu",
        'べ' => "be",
        'ぼ' => "bo",
        'ぱ' => "pa",
        'ぴ' => "pi",
        'ぷ' => "pu",
        'ぺ' => "pe",
        'ぽ' => "po",
        'ま' => "ma",
        'み' => "mi",
        'む' => "mu",
        'め' => "me",
        'も' => "mo",
        'や' | 'ゃ' => "ya",
        'ゆ' | 'ゅ' => "yu",
        'よ' | 'ょ' => "yo",
        'ら' => "ra",
        'り' => "ri",
        'る' => "ru",
        'れ' => "re",
        'ろ' => "ro",
        'わ' | 'ゎ' => "wa",
        'ゔ' => "vu",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_syllables() {
        for (kana, romaji) in [
            ("あいうえお", "aiueo"),
            ("かきくけこ", "kakikukeko"),
            ("さしすせそ", "sashisuseso"),
            ("たちつてと", "tachitsuteto"),
            ("なにぬねの", "naninuneno"),
            ("はひふへほ", "hahifuheho"),
            ("まみむめも", "mamimumemo"),
            ("やゆよ", "yayuyo"),
            ("らりるれろ", "rarirurero"),
            ("わを", "wao"),
            ("がぎぐげご", "gagigugego"),
            ("ざじずぜぞ", "zajizuzezo"),
            ("だぢづでど", "dajizudedo"),
            ("ばびぶべぼ", "babibubebo"),
            ("ぱぴぷぺぽ", "papipupepo"),
        ] {
            assert_eq!(to_romaji(kana), romaji, "{kana}");
        }
    }

    #[test]
    fn contracted_sounds() {
        for (kana, romaji) in [
            ("きゃ", "kya"),
            ("きゅ", "kyu"),
            ("きょ", "kyo"),
            ("しゃ", "sha"),
            ("しゅ", "shu"),
            ("しょ", "sho"),
            ("ちゃ", "cha"),
            ("ちゅ", "chu"),
            ("ちょ", "cho"),
            ("にゃ", "nya"),
            ("ひゃ", "hya"),
            ("みょ", "myo"),
            ("りゅ", "ryu"),
            ("ぎゃ", "gya"),
            ("じゃ", "ja"),
            ("じゅ", "ju"),
            ("じょ", "jo"),
            ("ぢゃ", "ja"),
            ("びゃ", "bya"),
            ("ぴょ", "pyo"),
            ("おちゃ", "ocha"),
            ("りょこう", "ryokou"),
        ] {
            assert_eq!(to_romaji(kana), romaji, "{kana}");
        }
    }

    #[test]
    fn a_lone_small_ya_is_not_a_contraction() {
        assert_eq!(to_romaji("あゃ"), "aya");
    }

    #[test]
    fn the_small_tsu_doubles_the_next_consonant() {
        for (kana, romaji) in [
            ("きって", "kitte"),
            ("まっち", "matchi"),
            ("ざっし", "zasshi"),
            ("いっぱい", "ippai"),
            ("ずっと", "zutto"),
            ("がっこう", "gakkou"),
            ("ちょっと", "chotto"),
            ("ざっしゃ", "zassha"),
            ("ベッド", "beddo"),
        ] {
            assert_eq!(to_romaji(kana), romaji, "{kana}");
        }
        // Nothing to double at the end or before a vowel: dropped.
        assert_eq!(to_romaji("あっ"), "a");
        assert_eq!(to_romaji("っあ"), "a");
    }

    #[test]
    fn n_gets_an_apostrophe_before_a_vowel_or_y() {
        assert_eq!(to_romaji("ほん"), "hon");
        assert_eq!(to_romaji("こんにちは"), "konnichiha");
        assert_eq!(to_romaji("きんえん"), "kin'en");
        assert_eq!(to_romaji("ほんや"), "hon'ya");
        assert_eq!(to_romaji("しんい"), "shin'i");
        assert_eq!(to_romaji("ほんだ"), "honda");
        assert_eq!(to_romaji("さんぽ"), "sanpo");
        assert_eq!(to_romaji("にほんご"), "nihongo");
    }

    #[test]
    fn the_long_mark_repeats_the_vowel() {
        assert_eq!(to_romaji("コーヒー"), "koohii");
        assert_eq!(to_romaji("ラーメン"), "raamen");
        assert_eq!(to_romaji("スーパー"), "suupaa");
        assert_eq!(to_romaji("シャツー"), "shatsuu");
        assert_eq!(to_romaji("ー"), "");
    }

    #[test]
    fn ou_and_ei_stay_as_written() {
        assert_eq!(to_romaji("おとうさん"), "otousan");
        assert_eq!(to_romaji("せんせい"), "sensei");
        assert_eq!(to_romaji("ありがとう"), "arigatou");
        assert_eq!(to_romaji("おはよう"), "ohayou");
        assert_eq!(to_romaji("おばあさん"), "obaasan");
        assert_eq!(to_romaji("おじいさん"), "ojiisan");
    }

    #[test]
    fn katakana_works_like_hiragana() {
        assert_eq!(to_romaji("アメリカ"), "amerika");
        assert_eq!(to_romaji("キャンセル"), "kyanseru");
        assert_eq!(to_romaji("ファイル"), "fairu");
        assert_eq!(to_romaji("ティー"), "tii");
        assert_eq!(to_romaji("ウィー"), "wii");
        assert_eq!(to_romaji("ヴァイオリン"), "vaiorin");
        assert_eq!(to_romaji("ジェット"), "jetto");
    }

    #[test]
    fn particles_are_not_special_and_other_text_is_untouched() {
        assert_eq!(to_romaji("わたしは"), "watashiha");
        assert_eq!(to_romaji("ほんをよむ"), "hon'oyomu");
        assert_eq!(to_romaji("雨"), "雨");
        assert_eq!(to_romaji("あめ。"), "ame。");
        assert_eq!(to_romaji("a b"), "a b");
        assert_eq!(to_romaji(""), "");
    }

    #[test]
    fn kana_detection_and_conversion() {
        assert_eq!(hiragana("コーヒーカップ"), "こーひーかっぷ");
        assert!(is_kana("あめ"));
        assert!(is_kana("コーヒー"));
        assert!(!is_kana("雨"));
        assert!(!is_kana("あ雨"));
    }
}
