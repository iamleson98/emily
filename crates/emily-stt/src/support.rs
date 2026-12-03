//! Pure helpers: prompt construction, language selection and confidence scoring.

/// Glossary portion of the initial prompt is capped at this many characters.
const MAX_GLOSSARY_CHARS: usize = 160;
/// The whole initial prompt (glossary plus previous utterance) is capped at this many characters.
const MAX_PROMPT_CHARS: usize = 220;
/// Previous text shorter than this budget is not worth including.
const MIN_PREVIOUS_CHARS: usize = 12;
/// The previous utterance is only put in the prompt for clips at least this long: on a short
/// clip whisper tends to echo the prompt back instead of hearing the new word.
pub(crate) const PREVIOUS_TEXT_MIN_SECS: f32 = 2.5;
/// A transcript that repeats the previous utterance is kept only above this confidence.
const ECHO_KEEP_CONFIDENCE: f32 = 0.80;

/// Lowercase letters and digits only, words joined by single spaces.
fn normalize_words(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// True when `needle` occurs in `haystack` on word boundaries (both normalised).
fn contains_words(haystack: &str, needle: &str) -> bool {
    format!(" {haystack} ").contains(&format!(" {needle} "))
}

/// The previous utterance as far as this clip is concerned: only a clip of at least
/// [`PREVIOUS_TEXT_MIN_SECS`] gets it in its prompt, so only then can it be echoed back.
pub(crate) fn prompt_previous(previous: Option<&str>, audio_secs: f32) -> Option<&str> {
    previous.filter(|_| audio_secs >= PREVIOUS_TEXT_MIN_SECS)
}

/// Characters added to a repeat of the previous text that still count as an echo of it (the
/// character version of "under 3 words").
const CJK_ECHO_EXTRA_CHARS: usize = 6;

/// Whether `text` has kana or CJK ideographs.
fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(c as u32,
            0x3040..=0x30ff   // hiragana, katakana
            | 0x31f0..=0x31ff // katakana extensions
            | 0x3400..=0x4dbf // CJK extension A
            | 0x4e00..=0x9fff // CJK ideographs
            | 0xf900..=0xfaff // compatibility ideographs
            | 0xff66..=0xff9f // half-width katakana
        )
    })
}

/// Letters and digits only, lowercased, with nothing between them.
fn normalize_chars(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// [`is_prompt_echo`] for text that has no word boundaries: the transcript sits wholly inside
/// the previous utterance, or contains it and adds only a few characters.
fn is_char_echo(text: &str, previous: &str) -> bool {
    let (text, prev) = (normalize_chars(text), normalize_chars(previous));
    if text.is_empty() || prev.is_empty() {
        return false;
    }
    if prev.contains(&text) {
        return true;
    }
    text.contains(&prev)
        && text.chars().count().saturating_sub(prev.chars().count()) < CJK_ECHO_EXTRA_CHARS
}

/// Did whisper just echo the initial prompt? The transcript equals or sits wholly inside the
/// previous utterance (or contains it and adds under 3 words) and the confidence is below
/// [`ECHO_KEEP_CONFIDENCE`]. A confident repeat is a genuine repeat and is kept.
pub(crate) fn is_prompt_echo(text: &str, previous: Option<&str>, confidence: f32) -> bool {
    if confidence >= ECHO_KEEP_CONFIDENCE {
        return false;
    }
    let previous = previous.unwrap_or_default();
    // Japanese and Chinese have no spaces between words: a partial echo ("ありがとう" of
    // "ありがとうございます") only shows when characters are compared.
    if has_cjk(text) || has_cjk(previous) {
        return is_char_echo(text, previous);
    }
    let text = normalize_words(text);
    let prev = normalize_words(previous);
    if text.is_empty() || prev.is_empty() {
        return false;
    }
    if contains_words(&prev, &text) {
        return true;
    }
    let (t, p) = (text.split(' ').count(), prev.split(' ').count());
    contains_words(&text, &prev) && t.saturating_sub(p) < 3
}

/// Build the whisper `initial_prompt`: `"Glossary: Tokio, NVDA."` followed by the user's previous
/// utterance for continuity. The glossary comes first and keeps whole entries only; previous
/// text is truncated (keeping its *end*, at a word boundary) so the total stays within
/// [`MAX_PROMPT_CHARS`]. `None` when there is nothing to say.
pub(crate) fn build_initial_prompt(
    vocabulary: &[String],
    previous: Option<&str>,
) -> Option<String> {
    const PREFIX: &str = "Glossary: ";
    let mut glossary = String::from(PREFIX);
    let mut any = false;
    for word in vocabulary {
        let word: String = word.chars().filter(|c| !c.is_control()).collect();
        let word = word.trim();
        if word.is_empty() {
            continue;
        }
        let sep = if any { ", " } else { "" };
        // +1 reserves the closing period.
        if glossary.chars().count() + sep.len() + word.chars().count() + 1 > MAX_GLOSSARY_CHARS {
            break;
        }
        glossary.push_str(sep);
        glossary.push_str(word);
        any = true;
    }
    let mut prompt = if any {
        glossary.push('.');
        glossary
    } else {
        String::new()
    };

    let prev: String = previous
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !prev.is_empty() {
        let used = prompt.chars().count() + usize::from(!prompt.is_empty());
        let budget = MAX_PROMPT_CHARS.saturating_sub(used);
        if budget >= MIN_PREVIOUS_CHARS || prompt.is_empty() {
            let tail = tail_at_word_boundary(&prev, budget);
            if !tail.is_empty() {
                if !prompt.is_empty() {
                    prompt.push(' ');
                }
                prompt.push_str(&tail);
            }
        }
    }
    (!prompt.is_empty()).then_some(prompt)
}

/// The last `max_chars` characters of `text`, starting at a word boundary when possible.
fn tail_at_word_boundary(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let skip = total - max_chars;
    let start = text.char_indices().nth(skip).map_or(text.len(), |(i, _)| i);
    let tail = &text[start..];
    // If we cut mid-word, drop the partial word.
    let cut_mid_word = text[..start]
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace())
        && tail.chars().next().is_some_and(|c| !c.is_whitespace());
    let tail = if cut_mid_word {
        tail.split_once(' ').map_or("", |(_, rest)| rest)
    } else {
        tail
    };
    tail.trim().to_owned()
}

/// Normalise the allowed-language list: lowercase two/three-letter codes, deduplicated, invalid
/// entries dropped. If `"auto"` appears anywhere the result is empty (unrestricted).
pub(crate) fn normalize_languages(languages: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in languages {
        let l = l.trim().to_ascii_lowercase();
        if l == "auto" {
            return Vec::new();
        }
        let valid = (2..=3).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_lowercase());
        if valid && !out.contains(&l) {
            out.push(l);
        }
    }
    out
}

/// The language to decode first: `prefer` when it is one of `allowed` (already normalised),
/// otherwise the first allowed language, or `None` when unrestricted.
pub(crate) fn primary_language(allowed: &[String], prefer: Option<&str>) -> Option<String> {
    let wanted = prefer.map(|p| p.trim().to_ascii_lowercase());
    wanted
        .filter(|p| allowed.contains(p))
        .or_else(|| allowed.first().cloned())
}

/// Choose the most probable language among `allowed`, given whisper's per-language
/// probabilities indexed by language id (`id_of` maps a code to its id).
pub(crate) fn pick_language(
    probs: &[f32],
    allowed: &[String],
    id_of: impl Fn(&str) -> Option<usize>,
) -> Option<String> {
    allowed
        .iter()
        .filter_map(|code| {
            let p = *probs.get(id_of(code)?)?;
            p.is_finite().then_some((code, p))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(code, _)| code.clone())
}

/// Clips up to this long fit one 30 s whisper window, so the encoder output left in the state
/// after a decode is the whole clip's (a longer clip is encoded window by window and only the
/// last one stays).
pub(crate) const ONE_WINDOW_SECS: f32 = 29.0;

/// The decoder's score for each language from the logits of its first step: language `id` is
/// the token `first_lang_token + id`. Scores are raw logits (higher is likelier), which is all
/// [`pick_language`] needs to rank them. `None` when the logits do not cover every language
/// (a model without language tokens) or hold no finite score.
pub(crate) fn language_scores(
    logits: &[f32],
    first_lang_token: usize,
    n_langs: usize,
) -> Option<Vec<f32>> {
    let scores = logits.get(first_lang_token..first_lang_token.checked_add(n_langs)?)?;
    scores
        .iter()
        .any(|s| s.is_finite())
        .then(|| scores.to_vec())
}

/// Below this confidence the primary-language decode is double-checked by language detection.
pub(crate) const SECOND_OPINION_BELOW: f32 = 0.55;

/// With several allowed languages the bar is higher: a wrong-language decode (Japanese speech
/// "translated" into English) often scores 0.75-0.85 while a right one scores 0.9 or more, and
/// the language check costs only one cheap encoder pass.
pub(crate) const LANGUAGE_CHECK_BELOW: f32 = 0.85;

/// Should the primary-language result be second-guessed (several languages allowed)? Low
/// confidence, nothing recognised, or text that looks like the wrong language was forced.
pub(crate) fn needs_second_opinion(pass: &crate::Pass) -> bool {
    pass.text.is_empty() || pass.confidence < LANGUAGE_CHECK_BELOW || pass.poor_fit
}

/// How much more confident a re-decode in another language must be to replace the first result.
pub(crate) const LANGUAGE_SWITCH_MARGIN: f32 = 0.05;

/// After language detection: is a re-decode worth its cost? Always when detection disagrees
/// with the first decode's language. When it agrees, only a wider beam can help, and only when
/// the first result was really doubtful (below [`SECOND_OPINION_BELOW`], a poor fit or empty),
/// so a 0.55-0.85 result confirmed as English costs just the detection pass.
pub(crate) fn redecode_after_detection(same: bool, beam: bool, best: &crate::Pass) -> bool {
    !same
        || (beam
            && (best.confidence < SECOND_OPINION_BELOW || best.poor_fit || best.text.is_empty()))
}

/// Should the re-decode `alt` replace the first result `best`? It must be more confident, must
/// not be a poor fit when the first was not, and needs a margin when it switches language.
pub(crate) fn keep_alt(best: &crate::Pass, alt: &crate::Pass) -> bool {
    // An empty first pass has nothing to protect: any text beats it.
    if alt.poor_fit && !best.poor_fit && !best.text.is_empty() {
        return false;
    }
    let margin = if alt.language != best.language {
        LANGUAGE_SWITCH_MARGIN
    } else {
        0.0
    };
    alt.confidence > best.confidence + margin
}

/// Is `c` hiragana, katakana (also half-width) or a CJK ideograph?
fn is_japanese_script(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}' | '\u{FF66}'..='\u{FF9F}')
}

/// Heuristic for "this text is what whisper produces when forced into the wrong language":
///
/// * at least four words, most of them one or two characters (syllables of another language
///   chopped into fragments), or
/// * `language` is English and the text contains two or more accented/non-ASCII letters, which
///   happens when whisper "translates" French or German speech and keeps the names, or
/// * `language` is Japanese but the text has no Japanese script at all (English speech forced
///   into Japanese comes out as English words).
pub(crate) fn looks_poor_fit(text: &str, language: Option<&str>) -> bool {
    if language == Some("ja")
        && text.chars().filter(|c| c.is_ascii_alphabetic()).count() >= 3
        && !text.chars().any(is_japanese_script)
    {
        return true;
    }
    if language == Some("en")
        && text
            .chars()
            .filter(|c| c.is_alphabetic() && !c.is_ascii())
            .count()
            >= 2
    {
        return true;
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() < 4 {
        return false;
    }
    let short = words
        .iter()
        .filter(|w| w.chars().filter(|c| c.is_alphanumeric()).count() <= 2)
        .count();
    short * 100 >= words.len() * 60
}

/// Transcript confidence in `0.0..=1.0`:
///
/// `mean(token_probs) * (1 - max(no_speech_probs))`
///
/// where `token_probs` are the probabilities of the text (non-special) tokens across all
/// segments and `no_speech_probs` are the per-segment no-speech probabilities. Non-finite
/// values are ignored; no tokens means `0.0`. Deterministic and side-effect free.
pub fn confidence(token_probs: &[f32], no_speech_probs: &[f32]) -> f32 {
    let (sum, n) = token_probs
        .iter()
        .filter(|p| p.is_finite())
        .fold((0.0f64, 0usize), |(s, n), &p| {
            (s + f64::from(p.clamp(0.0, 1.0)), n + 1)
        });
    if n == 0 {
        return 0.0;
    }
    let mean = (sum / n as f64) as f32;
    let no_speech = no_speech_probs
        .iter()
        .copied()
        .filter(|p| p.is_finite())
        .fold(0.0f32, f32::max)
        .clamp(0.0, 1.0);
    (mean * (1.0 - no_speech)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn echo_of_the_previous_utterance_is_caught() {
        let prev = Some("I wonder if I can't.");
        assert!(is_prompt_echo("I wonder if I can't", prev, 0.5));
        assert!(is_prompt_echo("I wonder", prev, 0.6));
        assert!(is_prompt_echo("I wonder if I can't. Okay.", prev, 0.6));
    }

    #[test]
    fn a_short_clip_has_no_previous_text_so_a_short_yes_is_not_an_echo() {
        let prev = Some("yes please stop the music now");
        assert_eq!(prompt_previous(prev, 1.0), None);
        assert_eq!(prompt_previous(prev, 2.49), None);
        assert_eq!(prompt_previous(prev, 2.5), prev);
        // "stop" sits inside the previous words: with the gated text it is kept.
        assert!(is_prompt_echo("stop", prev, 0.5));
        assert!(!is_prompt_echo("stop", prompt_previous(prev, 1.0), 0.5));
    }

    #[test]
    fn a_japanese_partial_echo_is_caught_by_characters() {
        let prev = Some("ありがとうございます。");
        // A part of the previous words, with no spaces to find it by.
        assert!(is_prompt_echo("ありがとう", prev, 0.5));
        assert!(is_prompt_echo("ありがとうございます", prev, 0.5));
        assert!(is_prompt_echo("ありがとうございます。はい", prev, 0.5));
        // A confident repeat, new words, and nothing to compare stay.
        assert!(!is_prompt_echo("ありがとう", prev, 0.9));
        assert!(!is_prompt_echo("天気はどうですか", prev, 0.5));
        assert!(!is_prompt_echo(
            "ありがとうございます。明日の天気を教えてください",
            prev,
            0.5
        ));
        assert!(!is_prompt_echo("ありがとう", None, 0.5));
        // Mixed text uses the same rule when either side has Japanese.
        assert!(is_prompt_echo("OK", Some("OKです"), 0.5));
        assert!(!is_prompt_echo("yes", Some("はい"), 0.5));
    }

    #[test]
    fn genuine_repeat_different_or_missing_text_is_kept() {
        let prev = Some("I wonder if I can't.");
        assert!(!is_prompt_echo("I wonder if I can't.", prev, 0.9));
        assert!(!is_prompt_echo("What is kanji?", prev, 0.5));
        assert!(!is_prompt_echo(
            "I wonder if I can't. Tell me about the weather today",
            prev,
            0.5
        ));
        assert!(!is_prompt_echo("hello", None, 0.1));
        assert!(!is_prompt_echo("", prev, 0.1));
        // Word boundaries: "can" is not inside "scan".
        assert!(!is_prompt_echo("can", Some("scan it"), 0.5));
    }

    #[test]
    fn language_scores_are_read_from_the_language_tokens() {
        // Tokens 3..=5 are languages 0..=2.
        let logits = [9.0, 9.0, 9.0, -1.0, 4.0, 2.5, 9.0];
        let scores = super::language_scores(&logits, 3, 3).unwrap();
        assert_eq!(scores, vec![-1.0, 4.0, 2.5]);
        let allowed = vec!["en".to_owned(), "ja".to_owned()];
        // Ids: en = 0, ja = 2, de = 1 (here): the likelier of the allowed ones wins, whatever
        // a language outside the set scores.
        let id_of = |c: &str| match c {
            "en" => Some(0),
            "de" => Some(1),
            "ja" => Some(2),
            _ => None,
        };
        assert_eq!(
            super::pick_language(&scores, &allowed, id_of).as_deref(),
            Some("ja")
        );
    }

    #[test]
    fn language_scores_refuse_short_or_unusable_logits() {
        assert_eq!(super::language_scores(&[1.0, 2.0], 1, 3), None);
        assert_eq!(super::language_scores(&[], 0, 1), None);
        assert_eq!(super::language_scores(&[1.0], usize::MAX, 2), None);
        assert_eq!(
            super::language_scores(&[f32::NAN, f32::NEG_INFINITY], 0, 2),
            None
        );
        // One finite score is enough: the others are skipped when picking.
        assert!(super::language_scores(&[f32::NAN, 1.0], 0, 2).is_some());
    }

    #[test]
    fn a_preferred_language_goes_first_only_when_it_is_allowed() {
        let allowed = vec!["en".to_owned(), "ja".to_owned()];
        let first = |p: Option<&str>| super::primary_language(&allowed, p);
        assert_eq!(first(None).as_deref(), Some("en"));
        assert_eq!(first(Some("ja")).as_deref(), Some("ja"));
        assert_eq!(first(Some(" JA ")).as_deref(), Some("ja"));
        assert_eq!(first(Some("en")).as_deref(), Some("en"));
        assert_eq!(
            first(Some("fr")).as_deref(),
            Some("en"),
            "not allowed: ignored"
        );
        assert_eq!(
            super::primary_language(&[], Some("ja")),
            None,
            "unrestricted"
        );
    }

    #[test]
    fn english_words_under_a_japanese_label_are_a_poor_fit() {
        assert!(super::looks_poor_fit(
            "What's the weather like?",
            Some("ja")
        ));
        assert!(!super::looks_poor_fit(
            "明日の天気はどうですか。",
            Some("ja")
        ));
        assert!(!super::looks_poor_fit("今日はMacで作業します", Some("ja")));
        assert!(
            !super::looks_poor_fit("ok", Some("ja")),
            "too short to judge"
        );
        assert!(!super::looks_poor_fit("What's the weather?", Some("en")));
    }

    fn pass_in(lang: &str, confidence: f32, poor_fit: bool, text: &str) -> crate::Pass {
        crate::Pass {
            text: text.into(),
            language: Some(lang.into()),
            confidence,
            poor_fit,
        }
    }

    #[test]
    fn a_confirmed_language_is_re_decoded_only_when_the_first_result_was_doubtful() {
        let ok = pass_in("en", 0.80, false, "hello");
        assert!(
            !super::redecode_after_detection(true, true, &ok),
            "0.55-0.85, agreed"
        );
        assert!(
            super::redecode_after_detection(false, false, &ok),
            "detection disagrees"
        );
        assert!(
            !super::redecode_after_detection(true, false, &pass_in("en", 0.3, false, "x")),
            "no beam"
        );
        assert!(super::redecode_after_detection(
            true,
            true,
            &pass_in("en", 0.4, false, "x")
        ));
        assert!(super::redecode_after_detection(
            true,
            true,
            &pass_in("en", 0.8, true, "x")
        ));
        assert!(super::redecode_after_detection(
            true,
            true,
            &pass_in("en", 0.8, false, "")
        ));
    }

    #[test]
    fn a_re_decode_must_beat_the_first_result_fairly() {
        let best = pass_in("en", 0.70, false, "a");
        assert!(super::keep_alt(&best, &pass_in("en", 0.75, false, "b")));
        assert!(!super::keep_alt(&best, &pass_in("en", 0.70, false, "b")));
        // A poor fit never replaces a good one, whatever its confidence.
        assert!(!super::keep_alt(&best, &pass_in("en", 0.99, true, "b")));
        // A poor fit may replace a poor fit.
        assert!(super::keep_alt(
            &pass_in("en", 0.5, true, "a"),
            &pass_in("en", 0.6, true, "b")
        ));
        // Switching language needs a margin.
        assert!(!super::keep_alt(&best, &pass_in("ja", 0.73, false, "b")));
        assert!(super::keep_alt(&best, &pass_in("ja", 0.76, false, "b")));
        // An empty first pass has nothing to protect: even a poor fit beats it.
        assert!(super::keep_alt(
            &pass_in("en", 0.0, false, ""),
            &pass_in("ja", 0.4, true, "b")
        ));
    }

    #[test]
    fn several_languages_get_a_language_check_below_85_percent() {
        let pass = |confidence: f32| crate::Pass {
            text: "hello there".into(),
            language: Some("en".into()),
            confidence,
            poor_fit: false,
        };
        assert!(super::needs_second_opinion(&pass(0.80)));
        assert!(!super::needs_second_opinion(&pass(0.90)));
    }

    #[test]
    fn poor_fit_detects_fragmented_text() {
        assert!(super::looks_poor_fit("ti we o ha no to ay", None));
        assert!(!super::looks_poor_fit(
            "what is the weather in Hanoi today",
            Some("en")
        ));
        assert!(!super::looks_poor_fit("I am ok", Some("en")));
        assert!(!super::looks_poor_fit("", None));
        // Foreign names kept in an English "translation" are a tell; one accent is not.
        assert!(super::looks_poor_fit(
            "Meet me at Zürich café today",
            Some("en")
        ));
        assert!(!super::looks_poor_fit("Let's meet at the café", Some("en")));
        assert!(!super::looks_poor_fit("Das Wetter in Zürich", Some("de")));
        // CJK text has no spaces, so it is a single "word" and never flagged.
        assert!(!super::looks_poor_fit("今天天气怎么样", Some("zh")));
    }

    #[test]
    fn second_opinion_rules() {
        let pass = |text: &str, confidence: f32, poor_fit: bool| crate::Pass {
            text: text.into(),
            language: Some("en".into()),
            confidence,
            poor_fit,
        };
        assert!(!super::needs_second_opinion(&pass("hello", 0.9, false)));
        assert!(super::needs_second_opinion(&pass("hello", 0.84, false)));
        assert!(!super::needs_second_opinion(&pass("hello", 0.85, false)));
        assert!(super::needs_second_opinion(&pass("", 0.9, false)));
        assert!(super::needs_second_opinion(&pass("hello", 0.9, true)));
    }

    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn prompt_empty_cases() {
        assert_eq!(build_initial_prompt(&[], None), None);
        assert_eq!(build_initial_prompt(&v(&["  ", ""]), Some("   ")), None);
    }

    #[test]
    fn prompt_glossary_only_ends_with_period() {
        assert_eq!(
            build_initial_prompt(&v(&["Tokio", "NVDA"]), None).as_deref(),
            Some("Glossary: Tokio, NVDA.")
        );
    }

    #[test]
    fn prompt_glossary_first_then_previous() {
        let p = build_initial_prompt(&v(&["Tokio"]), Some("what is the weather")).expect("prompt");
        assert_eq!(p, "Glossary: Tokio. what is the weather");
    }

    #[test]
    fn prompt_previous_only() {
        assert_eq!(
            build_initial_prompt(&[], Some("  hello \n there ")).as_deref(),
            Some("hello there")
        );
    }

    #[test]
    fn prompt_total_is_capped_and_glossary_whole_entries() {
        let vocab: Vec<String> = (0..100).map(|i| format!("Term{i}")).collect();
        let prev = "word ".repeat(100);
        let p = build_initial_prompt(&vocab, Some(&prev)).expect("prompt");
        assert!(
            p.chars().count() <= MAX_PROMPT_CHARS,
            "{}",
            p.chars().count()
        );
        let (glossary, _) = p.split_once(". ").expect("glossary then previous");
        assert!(glossary.chars().count() < MAX_GLOSSARY_CHARS);
        assert!(glossary.starts_with("Glossary: Term0, Term1"));
        assert!(!glossary.ends_with(','));
    }

    #[test]
    fn previous_text_keeps_its_end_at_word_boundary() {
        let prev = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima";
        let p = build_initial_prompt(&[], Some(prev)).expect("prompt");
        assert!(p.chars().count() <= MAX_PROMPT_CHARS);
        // Short enough to fit whole here.
        assert_eq!(p, prev);

        let long = format!("{} tail words end", "x".repeat(300));
        let p = build_initial_prompt(&[], Some(&long)).expect("prompt");
        assert!(p.ends_with("tail words end"));
        assert!(p.chars().count() <= MAX_PROMPT_CHARS);
        assert!(!p.starts_with('x'), "partial word dropped: {p}");
    }

    #[test]
    fn tiny_budget_skips_previous() {
        let vocab: Vec<String> = (0..100).map(|i| format!("Term{i}")).collect();
        let p = build_initial_prompt(&vocab, Some("hello there friend")).expect("prompt");
        assert!(p.chars().count() <= MAX_PROMPT_CHARS);
    }

    #[test]
    fn prompt_strips_control_chars() {
        assert_eq!(
            build_initial_prompt(&v(&["a\0b\n"]), None).as_deref(),
            Some("Glossary: ab.")
        );
    }

    #[test]
    fn language_normalisation() {
        assert!(normalize_languages(&[]).is_empty());
        assert_eq!(
            normalize_languages(&v(&["EN", " ja ", "en"])),
            v(&["en", "ja"])
        );
        assert!(normalize_languages(&v(&["en", "auto"])).is_empty());
        assert_eq!(
            normalize_languages(&v(&["e\0n", "english", "fr"])),
            v(&["fr"])
        );
    }

    #[test]
    fn picks_best_allowed_language() {
        // id 0=en, 1=ja, 2=zh, 3=de
        let ids = |c: &str| ["en", "ja", "zh", "de"].iter().position(|x| *x == c);
        let probs = [0.10, 0.25, 0.05, 0.60];
        // de is the global winner but not allowed.
        assert_eq!(
            pick_language(&probs, &v(&["en", "ja"]), ids).as_deref(),
            Some("ja")
        );
        assert_eq!(
            pick_language(&probs, &v(&["en", "de"]), ids).as_deref(),
            Some("de")
        );
        assert_eq!(pick_language(&probs, &v(&["xx"]), ids), None);
        assert_eq!(pick_language(&[], &v(&["en"]), ids), None);
        assert_eq!(
            pick_language(&[f32::NAN, 0.1], &v(&["en", "ja"]), ids).as_deref(),
            Some("ja")
        );
    }

    #[test]
    fn confidence_formula() {
        let c = confidence(&[0.9, 0.7, 0.8], &[0.1, 0.05]);
        assert!((c - 0.8 * 0.9).abs() < 1e-6, "{c}");
        assert_eq!(confidence(&[], &[0.0]), 0.0);
        assert!((confidence(&[1.0], &[]) - 1.0).abs() < 1e-6);
        assert_eq!(confidence(&[0.9], &[1.0]), 0.0);
    }

    #[test]
    fn confidence_ignores_garbage_and_clamps() {
        let c = confidence(&[f32::NAN, 0.5, 2.0], &[f32::NAN, -1.0]);
        assert!((c - 0.75).abs() < 1e-6, "{c}");
        assert!(confidence(&[0.0], &[0.0]).abs() < 1e-9);
    }
}
