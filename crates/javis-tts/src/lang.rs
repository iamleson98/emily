//! Script-based language detection for routing speech to the right voice.
//!
//! This is deliberately a cheap heuristic over Unicode scripts, not a language identifier: it
//! only needs to tell apart the languages Javis has dedicated voices for (Japanese, Chinese,
//! Vietnamese) from "everything else" (the default voice).

/// Letters that only occur in Vietnamese among the Latin-script languages we care about:
/// `đ ă ơ ư` and every vowel carrying a dot-below, hook-above, tilde-on-circumflex, horn or
/// breve combination, in both cases.
const VI_STRONG: &str = "đăơư\
ạảãẹẻẽịỉĩọỏõụủũỳỵỷỹ\
ấầẩẫậắằẳẵặếềểễệốồổỗộớờởỡợứừửữự\
ĐĂƠƯ\
ẠẢÃẸẺẼỊỈĨỌỎÕỤỦŨỲỴỶỸ\
ẤẦẨẪẬẮẰẲẴẶẾỀỂỄỆỐỒỔỖỘỚỜỞỠỢỨỪỬỮỰ";

/// Tone-marked or circumflexed vowels that Vietnamese shares with French, Portuguese and others.
/// One of these (a loanword like "café" or "à la carte") proves nothing; several do.
/// `é` and `è` are left out because they are by far the most common loanword accents.
const VI_WEAK: &str = "àáâãêôìíòóõùúýÀÁÂÃÊÔÌÍÒÓÕÙÚÝ";

/// How many weak characters make a Latin text Vietnamese.
const WEAK_THRESHOLD: usize = 2;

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
/// * Latin text with Vietnamese-specific letters or diacritics gives `"vi"`;
/// * anything else gives `None` (use the default voice).
///
/// A single accented loanword (`café`) does not make Latin text Vietnamese. Decomposed (NFD)
/// text is handled for the Vietnamese-specific combining marks.
pub fn detect_language(text: &str) -> Option<&'static str> {
    let (mut han, mut weak) = (false, 0usize);
    for c in text.chars() {
        if is_kana(c) {
            return Some("ja");
        }
        if is_han(c) {
            han = true;
        } else if VI_STRONG.contains(c)
            // Combining horn, breve, dot below, hook above: Vietnamese only.
            || matches!(c, '\u{031B}' | '\u{0306}' | '\u{0323}' | '\u{0309}')
        {
            // Strong evidence, but a Han character later in the text still wins; keep scanning.
            weak = usize::MAX;
        } else if VI_WEAK.contains(c)
            || matches!(c, '\u{0300}' | '\u{0301}' | '\u{0302}' | '\u{0303}')
        {
            weak = weak.saturating_add(1);
        }
    }
    if han {
        Some("zh")
    } else if weak >= WEAK_THRESHOLD {
        Some("vi")
    } else {
        None
    }
}

/// A run of consecutive words to be spoken by one voice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    /// `"vi"`, `"ja"` or `"zh"`; `None` = the default voice.
    pub(crate) lang: Option<&'static str>,
    /// The span's text.
    pub(crate) text: String,
}

/// Common English function words (and a few greetings) that Vietnamese does not also spell
/// without diacritics (`an`, `to`, `do`, `me`, `no`, `a` are deliberately absent).
const ENGLISH_WORDS: &[&str] = &[
    "the",
    "is",
    "are",
    "was",
    "were",
    "been",
    "of",
    "for",
    "with",
    "and",
    "or",
    "but",
    "it",
    "its",
    "it's",
    "this",
    "that",
    "these",
    "those",
    "i",
    "i'm",
    "i'll",
    "you",
    "she",
    "they",
    "my",
    "your",
    "his",
    "her",
    "our",
    "their",
    "what",
    "what's",
    "how",
    "does",
    "did",
    "not",
    "will",
    "would",
    "should",
    "could",
    "have",
    "has",
    "had",
    "there",
    "here",
    "from",
    "by",
    "in",
    "if",
    "let's",
    "good",
    "morning",
    "afternoon",
    "evening",
    "hello",
    "hi",
    "hey",
    "thanks",
    "thank",
    "please",
    "weather",
    "today",
    "tomorrow",
    "yes",
    "okay",
];

/// A Vietnamese run with fewer Vietnamese words than this survives only when the English
/// words around it do not outnumber its words: `Đà Nẵng` in an English sentence stays English.
const CONFIDENT_VI_WORDS: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Kana (`ja`) or Han (`zh`) text.
    Cjk(&'static str),
    /// Strong Vietnamese evidence.
    Vi,
    /// Exactly one weak diacritic: Vietnamese only next to other Vietnamese.
    Weak,
    /// No evidence (plain ASCII, digits, punctuation).
    Neutral,
    /// A common English word.
    English,
}

struct Word {
    text: String,
    space_before: bool,
    kind: Kind,
}

fn is_cjk(c: char) -> bool {
    is_kana(c)
        || is_han(c)
        || matches!(c, '\u{3000}'..='\u{303F}' | '\u{FF00}'..='\u{FF65}' | '\u{30FC}')
}

/// `(has a strong Vietnamese letter, number of weak ones)`.
fn vi_evidence(text: &str) -> (bool, usize) {
    let (mut strong, mut weak) = (false, 0usize);
    for c in text.chars() {
        if VI_STRONG.contains(c) || matches!(c, '\u{031B}' | '\u{0306}' | '\u{0323}' | '\u{0309}') {
            strong = true;
        } else if VI_WEAK.contains(c)
            || matches!(c, '\u{0300}' | '\u{0301}' | '\u{0302}' | '\u{0303}')
        {
            weak += 1;
        }
    }
    (strong, weak)
}

fn classify(piece: &str) -> Kind {
    if piece.chars().any(is_cjk) {
        return Kind::Cjk(if piece.chars().any(is_kana) {
            "ja"
        } else {
            "zh"
        });
    }
    let (strong, weak) = vi_evidence(piece);
    if strong || weak >= WEAK_THRESHOLD {
        return Kind::Vi;
    }
    if weak == 1 {
        return Kind::Weak;
    }
    let bare = piece
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
        .replace('\u{2019}', "'");
    if ENGLISH_WORDS.contains(&bare.as_str()) {
        Kind::English
    } else {
        Kind::Neutral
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
                kind: classify(piece),
            });
        }
    }
    words
}

/// Single-diacritic words next to Vietnamese words (or each other) are Vietnamese; the rest
/// carry no evidence.
fn resolve_weak(words: &mut [Word]) {
    loop {
        let mut changed = false;
        for i in 0..words.len() {
            if words[i].kind != Kind::Weak {
                continue;
            }
            let near = |j: Option<usize>| {
                j.and_then(|j| words.get(j))
                    .is_some_and(|w| matches!(w.kind, Kind::Vi | Kind::Weak))
            };
            if near(i.checked_sub(1)) || near(Some(i + 1)) {
                words[i].kind = Kind::Vi;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for w in words.iter_mut().filter(|w| w.kind == Kind::Weak) {
        w.kind = Kind::Neutral;
    }
}

/// Turn Vietnamese words into plain ones where they are just a name inside an English sentence.
fn demote_unconvincing_vi(words: &mut [Word]) {
    let english = words.iter().filter(|w| w.kind == Kind::English).count();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut last: Option<usize> = None;
    for (i, w) in words.iter().enumerate() {
        if w.kind != Kind::Vi {
            continue;
        }
        let joined = last.is_some_and(|l| words[l + 1..i].iter().all(|g| g.kind == Kind::Neutral));
        match groups.last_mut() {
            Some(g) if joined => g.push(i),
            _ => groups.push(vec![i]),
        }
        last = Some(i);
    }
    for g in groups {
        if g.len() < CONFIDENT_VI_WORDS && english >= g.len() {
            for i in g {
                words[i].kind = Kind::Neutral;
            }
        }
    }
}

/// The language of each word. Words without evidence join the neighbouring dedicated-voice span
/// up to the first English word, preferring a Vietnamese neighbour; the rest use the default.
fn assign(words: &[Word]) -> Vec<Option<&'static str>> {
    let mut langs: Vec<Option<&'static str>> = words
        .iter()
        .map(|w| match w.kind {
            Kind::Cjk(l) => Some(l),
            Kind::Vi => Some("vi"),
            _ => None,
        })
        .collect();
    let strong = |w: &Word| matches!(w.kind, Kind::Cjk(_) | Kind::Vi);
    let mut i = 0;
    while i < words.len() {
        if strong(&words[i]) {
            i += 1;
            continue;
        }
        let a = i;
        while i < words.len() && !strong(&words[i]) {
            i += 1;
        }
        let b = i;
        // Only Vietnamese absorbs neighbouring plain words (loanwords inside Vietnamese);
        // English next to Japanese or Chinese text keeps the default voice.
        let vi = |l: Option<&'static str>| l.filter(|l| *l == "vi");
        let before = vi(a.checked_sub(1).and_then(|j| langs[j]));
        let after = vi(langs.get(b).copied().flatten());
        let run = &words[a..b];
        let first_en = run.iter().position(|w| w.kind == Kind::English);
        let last_en = run.iter().rposition(|w| w.kind == Kind::English);
        match (first_en, last_en) {
            (Some(f), Some(l)) => {
                langs[a..a + f].fill(before);
                langs[a + l + 1..b].fill(after);
            }
            _ => langs[a..b].fill(after.or(before)),
        }
    }
    langs
}

/// Split `text` into runs of words for the voice that should speak them.
///
/// * Japanese (kana) and Chinese (Han) text always gets its own span.
/// * Vietnamese words (any letter that exists only in Vietnamese, or several tone marks) form
///   a Vietnamese span, absorbing plain ASCII words around them (loanwords such as `iPhone`)
///   up to the nearest common English word. A short Vietnamese run (under three words) inside
///   an English sentence, such as a place or person name, stays with the English voice.
/// * Everything else is the default voice (`lang: None`).
///
/// Adjacent words of the same language share a span. Empty text gives no spans.
pub(crate) fn split_spans(text: &str) -> Vec<Span> {
    let mut words = tokenize(text);
    // Kana anywhere makes the Han words Japanese too (kanji-only words are common in Japanese).
    if words.iter().any(|w| w.kind == Kind::Cjk("ja")) {
        for w in &mut words {
            if w.kind == Kind::Cjk("zh") {
                w.kind = Kind::Cjk("ja");
            }
        }
    }
    resolve_weak(&mut words);
    demote_unconvincing_vi(&mut words);
    let langs = assign(&words);
    let mut spans: Vec<Span> = Vec::new();
    for (w, lang) in words.into_iter().zip(langs) {
        match spans.last_mut() {
            Some(s) if s.lang == lang => {
                if w.space_before {
                    s.text.push(' ');
                }
                s.text.push_str(&w.text);
            }
            _ => spans.push(Span { lang, text: w.text }),
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::detect_language as d;

    #[test]
    fn vietnamese_with_many_diacritics() {
        assert_eq!(d("Thời tiết ở Hà Nội hôm nay thế nào?"), Some("vi"));
        assert_eq!(d("Tôi muốn đặt một chuyến bay đến Đà Nẵng."), Some("vi"));
        assert_eq!(d("Xin chào, bạn khỏe không?"), Some("vi"));
    }

    #[test]
    fn vietnamese_with_few_diacritics() {
        // One strong letter is enough.
        assert_eq!(d("Toi muon an pho ở day"), Some("vi"));
        assert_eq!(d("Ban co khoe khong đi"), Some("vi"));
        assert_eq!(d("Hom nay troi dep qua, minh di choi nhe ạ"), Some("vi"));
        // Two weak diacritics (no strong ones).
        assert_eq!(d("Xin chào cô"), Some("vi"));
        // Pure ASCII Vietnamese is indistinguishable from English.
        assert_eq!(d("Toi muon an pho"), None);
    }

    #[test]
    fn decomposed_vietnamese() {
        // "Việt Nam" in NFD: e + circumflex + dot below.
        assert_eq!(d("Vie\u{0302}\u{0323}t Nam"), Some("vi"));
        assert_eq!(d("Ba\u{0323}n"), Some("vi"));
    }

    #[test]
    fn english_with_a_loanword_is_default() {
        assert_eq!(d("Let's grab a café after lunch."), None);
        assert_eq!(d("Order a crème brûlée and a piña colada."), None);
        assert_eq!(d("The weather in Hanoi is nice today."), None);
        assert_eq!(d(""), None);
        assert_eq!(d("  12:30 !? "), None);
        // A single weak diacritic, even a Vietnamese-leaning one, is not enough.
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
        // Han beats Vietnamese diacritics in the same chunk, regardless of order.
        assert_eq!(d("Phở 牛肉粉 ngon quá"), Some("zh"));
        assert_eq!(d("牛肉粉 Phở ngon quá"), Some("zh"));
        // English words around Vietnamese still read as Vietnamese.
        assert_eq!(d("Open the file Hà Nội.txt please, tôi cần nó"), Some("vi"));
    }

    use super::{Span, split_spans};

    fn spans(text: &str) -> Vec<(Option<&'static str>, String)> {
        split_spans(text)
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
        assert_eq!(spans("12:30 !?"), one(None, "12:30 !?"));
    }

    #[test]
    fn vietnamese_sentence_stays_vietnamese_with_loanwords() {
        for t in [
            "Thời tiết ở Hà Nội hôm nay thế nào?",
            "Xin chào, bạn khỏe không?",
            "Xin chào cô",
            "Tôi muốn mở Spotify và nghe nhạc.",
            "Bật iPhone hotspot giúp tôi nhé",
            "Toi muon an pho ở day",
        ] {
            assert_eq!(spans(t), one(Some("vi"), t), "{t}");
        }
    }

    #[test]
    fn english_sentence_with_a_vietnamese_name_stays_english() {
        for t in [
            "The weather in Đà Nẵng is 31 degrees",
            "Good morning, Lê Minh",
            "Good morning, Đà Nẵng",
            "I live in Hà Nội",
            "Please call Nguyễn Văn An for me",
            "Phở is great",
        ] {
            assert_eq!(spans(t), one(None, t), "{t}");
        }
    }

    #[test]
    fn mixed_sentence_splits_into_spans() {
        assert_eq!(
            spans("Tôi muốn đặt chuyến bay đến Đà Nẵng and I will pay by card"),
            vec![
                (Some("vi"), "Tôi muốn đặt chuyến bay đến Đà Nẵng".to_owned()),
                (None, "and I will pay by card".to_owned()),
            ]
        );
        let s = spans("Please say hello. Xin chào, tôi là Javis");
        assert_eq!(s[0], (None, "Please say hello.".to_owned()));
        assert_eq!(s[1], (Some("vi"), "Xin chào, tôi là Javis".to_owned()));
    }

    #[test]
    fn english_words_stop_vietnamese_absorption() {
        let s = spans("Tôi thích the Beatles và nhạc rock");
        assert_eq!(s[0], (Some("vi"), "Tôi thích".to_owned()));
        assert_eq!(s[1], (None, "the".to_owned()));
        assert_eq!(s[2].0, Some("vi"));
        assert!(s[2].1.starts_with("Beatles và"), "{s:?}");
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
}
