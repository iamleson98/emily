//! Script-based language detection for routing speech to the right voice.
//!
//! This is deliberately a cheap heuristic over Unicode scripts, not a language identifier: it
//! only needs to tell apart the languages Emily can have dedicated voices for (Japanese,
//! Chinese) from "everything else" (the default voice).

fn is_kana(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{309F}' // hiragana
        | '\u{30A0}'..='\u{30FF}' // katakana
        | '\u{31F0}'..='\u{31FF}' // katakana phonetic extensions
        | '\u{FF66}'..='\u{FF9F}') // half-width katakana
}

fn is_han(c: char) -> bool {
    matches!(c,
        '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{20000}'..='\u{2FA1F}')
}

/// Detect the language of `text` from its script:
///
/// * any kana gives `"ja"`;
/// * Han characters without kana give `"zh"`;
/// * anything else gives `None` (use the default voice).
pub fn detect_language(text: &str) -> Option<&'static str> {
    detect_language_with(text, "zh")
}

/// Like [`detect_language`], with `kanji_language` (`"ja"` or `"zh"`) as the language of Han
/// text that has no kana to tell Japanese from Chinese.
pub fn detect_language_with(text: &str, kanji_language: &'static str) -> Option<&'static str> {
    let mut han = false;
    for c in text.chars() {
        if is_kana(c) {
            return Some("ja");
        }
        han |= is_han(c);
    }
    han.then_some(kanji_language)
}

/// The language label for a `tts.kanji_language` setting: `"zh"` only for `zh`, else `"ja"`.
pub(crate) fn kanji_label(setting: &str) -> &'static str {
    if setting.trim().eq_ignore_ascii_case("zh") {
        "zh"
    } else {
        "ja"
    }
}

/// A run of consecutive words to be spoken by one voice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    /// `"ja"` or `"zh"`; `None` = the default voice.
    pub(crate) lang: Option<&'static str>,
    /// The span's text.
    pub(crate) text: String,
}

struct Word {
    text: String,
    space_before: bool,
    /// `"ja"` / `"zh"` for kana / Han text, `None` for anything else.
    lang: Option<&'static str>,
}

fn is_cjk(c: char) -> bool {
    is_kana(c)
        || is_han(c)
        || matches!(c, '\u{3000}'..='\u{303F}' | '\u{FF00}'..='\u{FF65}' | '\u{30FC}')
}

fn classify(piece: &str) -> Option<&'static str> {
    if !piece.chars().any(is_cjk) {
        None
    } else if piece.chars().any(is_kana) {
        Some("ja")
    } else {
        Some("zh")
    }
}

/// Whitespace-separated words, additionally split where CJK text meets other text.
fn tokenize(text: &str) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for token in text.split_whitespace() {
        let mut pieces = Vec::new();
        let (mut start, mut prev) = (0, None);
        for (idx, c) in token.char_indices() {
            // ASCII punctuation stays with the text before it.
            let cjk = if c.is_ascii_punctuation() {
                prev.unwrap_or(false)
            } else {
                is_cjk(c)
            };
            if prev.is_some_and(|p| p != cjk) {
                pieces.push(&token[start..idx]);
                start = idx;
            }
            prev = Some(cjk);
        }
        pieces.push(&token[start..]);
        for (n, piece) in pieces.into_iter().enumerate() {
            words.push(Word {
                text: piece.to_owned(),
                space_before: n == 0 && !words.is_empty(),
                lang: classify(piece),
            });
        }
    }
    words
}

/// Split `text` into runs of words for the voice that should speak them.
///
/// * Japanese (kana) and Chinese (Han) text always gets its own span, even without spaces.
/// * Everything else is the default voice (`lang: None`).
///
/// Han-only words (no kana anywhere in `text`) are labelled `kanji_language` (`"ja"`/`"zh"`).
/// Adjacent words of the same language share a span. Empty text gives no spans.
pub(crate) fn split_spans(text: &str, kanji_language: &'static str) -> Vec<Span> {
    let mut words = tokenize(text);
    // Kana anywhere makes the Han words Japanese too (kanji-only words are common in Japanese).
    if words.iter().any(|w| w.lang == Some("ja")) {
        for w in &mut words {
            if w.lang == Some("zh") {
                w.lang = Some("ja");
            }
        }
    }
    for w in &mut words {
        if w.lang == Some("zh") {
            w.lang = Some(kanji_language);
        }
    }
    let mut spans: Vec<Span> = Vec::new();
    for w in words {
        match spans.last_mut() {
            Some(s) if s.lang == w.lang => {
                if w.space_before {
                    s.text.push(' ');
                }
                s.text.push_str(&w.text);
            }
            _ => spans.push(Span {
                lang: w.lang,
                text: w.text,
            }),
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::detect_language as d;

    #[test]
    fn english_with_a_loanword_is_default() {
        assert_eq!(d("Let's grab a café after lunch."), None);
        assert_eq!(d("Order a crème brûlée and a piña colada."), None);
        assert_eq!(d("The weather in Hanoi is nice today."), None);
        assert_eq!(d("Phở in Đà Nẵng"), None);
        assert_eq!(d(""), None);
        assert_eq!(d("  12:30 !? "), None);
        // A single accented word is not another language.
        assert_eq!(d("She said voilà"), None);
    }

    #[test]
    fn japanese() {
        assert_eq!(d("今日の天気はどうですか？"), Some("ja"));
        assert_eq!(d("コーヒーをください"), Some("ja"));
        assert_eq!(d("ありがとう"), Some("ja"));
        // Kana beats Han even when Han dominates.
        assert_eq!(d("東京の天気予報を教えて"), Some("ja"));
    }

    #[test]
    fn chinese() {
        assert_eq!(d("今天天气怎么样？"), Some("zh"));
        assert_eq!(d("请帮我订一张去北京的机票"), Some("zh"));
    }

    #[test]
    fn mixed_scripts() {
        // Han inside an English sentence routes to Chinese; kana beats everything.
        assert_eq!(d("Please say 你好 to her"), Some("zh"));
        assert_eq!(d("Say こんにちは and 你好"), Some("ja"));
    }

    use super::{Span, split_spans};

    fn spans(text: &str) -> Vec<(Option<&'static str>, String)> {
        spans_k(text, "zh")
    }

    fn spans_k(text: &str, kanji: &'static str) -> Vec<(Option<&'static str>, String)> {
        split_spans(text, kanji)
            .into_iter()
            .map(|Span { lang, text }| (lang, text))
            .collect()
    }

    fn one(lang: Option<&'static str>, text: &str) -> Vec<(Option<&'static str>, String)> {
        vec![(lang, text.to_owned())]
    }

    #[test]
    fn plain_english_is_one_default_span() {
        assert_eq!(spans(""), vec![]);
        assert_eq!(spans("  "), vec![]);
        assert_eq!(
            spans("What is the weather like today?"),
            one(None, "What is the weather like today?")
        );
        assert_eq!(spans("Let's grab a café."), one(None, "Let's grab a café."));
        assert_eq!(spans("Phở in Đà Nẵng"), one(None, "Phở in Đà Nẵng"));
        assert_eq!(spans("12:30 !?"), one(None, "12:30 !?"));
    }

    #[test]
    fn cjk_gets_its_own_span() {
        assert_eq!(
            spans("Please say 你好 to her"),
            vec![
                (None, "Please say".to_owned()),
                (Some("zh"), "你好".to_owned()),
                (None, "to her".to_owned()),
            ]
        );
        assert_eq!(spans("今日の天気は?"), one(Some("ja"), "今日の天気は?"));
        assert_eq!(spans("東京 の 天気"), one(Some("ja"), "東京 の 天気"));
        // Han and kana never merge into one span with Latin text, even without spaces.
        assert_eq!(
            spans("你好,hello"),
            vec![(Some("zh"), "你好,".to_owned()), (None, "hello".to_owned())]
        );
    }

    #[test]
    fn han_only_text_follows_the_kanji_language() {
        let text = "The word 日本 means Japan.";
        assert_eq!(
            spans_k(text, "ja"),
            vec![
                (None, "The word".to_owned()),
                (Some("ja"), "日本".to_owned()),
                (None, "means Japan.".to_owned()),
            ]
        );
        assert_eq!(spans_k(text, "zh")[1], (Some("zh"), "日本".to_owned()));
        // Kana anywhere in the sentence already decides: unchanged by the setting.
        assert_eq!(
            spans_k("今日の天気は?", "zh"),
            one(Some("ja"), "今日の天気は?")
        );
        assert_eq!(super::detect_language_with("日本", "ja"), Some("ja"));
        assert_eq!(super::detect_language_with("日本", "zh"), Some("zh"));
        assert_eq!(super::kanji_label("ZH"), "zh");
        assert_eq!(super::kanji_label("anything"), "ja");
    }

    #[test]
    fn quoted_kana_is_a_japanese_span_inside_english() {
        assert_eq!(
            spans_k("「にっぽん」This phrase means \"Japan\".", "ja"),
            vec![
                (Some("ja"), "「にっぽん」".to_owned()),
                (None, "This phrase means \"Japan\".".to_owned()),
            ]
        );
    }
}
