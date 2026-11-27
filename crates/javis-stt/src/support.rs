//! Pure helpers: prompt construction, language selection and confidence scoring.

/// Glossary portion of the initial prompt is capped at this many characters.
const MAX_GLOSSARY_CHARS: usize = 160;
/// The whole initial prompt (glossary plus previous utterance) is capped at this many characters.
const MAX_PROMPT_CHARS: usize = 220;
/// Previous text shorter than this budget is not worth including.
const MIN_PREVIOUS_CHARS: usize = 12;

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

/// Below this confidence the primary-language decode is double-checked by language detection.
pub(crate) const SECOND_OPINION_BELOW: f32 = 0.55;

/// Should the primary-language result be second-guessed? Low confidence, nothing recognised, or
/// text that looks like the wrong language was forced.
pub(crate) fn needs_second_opinion(pass: &crate::Pass) -> bool {
    pass.text.is_empty() || pass.confidence < SECOND_OPINION_BELOW || pass.poor_fit
}

/// Heuristic for "this text is what whisper produces when forced into the wrong language":
///
/// * at least four words, most of them one or two characters (syllables of another language
///   chopped into fragments), or
/// * `language` is English and the text contains two or more accented/non-ASCII letters, which
///   happens when whisper "translates" Vietnamese or French speech and keeps the names.
pub(crate) fn looks_poor_fit(text: &str, language: Option<&str>) -> bool {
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

/// Common English words that are not also common Vietnamese words written without diacritics.
const ENGLISH_WORDS: &[&str] = &[
    "i", "is", "it", "of", "the", "and", "are", "you", "what", "whats", "how", "who", "why",
    "when", "where", "for", "with", "this", "that", "there", "have", "has", "will", "would",
    "could", "should", "please", "my", "your", "tell", "show", "open", "from", "about", "today",
    "tomorrow", "weather", "time", "thanks", "thank", "hello", "hey", "yes", "not", "just", "like",
    "want", "need", "was", "been", "can", "me", "play", "stop", "start", "write",
];

/// Does `text` read as English? It has no letters outside ASCII (so no Vietnamese-specific
/// letters or tone marks) and at least 30% of its words are common English words.
///
/// Used to catch a decode forced to Vietnamese over English speech: whisper then answers with
/// confident but wrong text, which is mostly plain ASCII English-looking words with none of
/// Vietnamese's marks. Real Vietnamese always carries `ă â đ ê ô ơ ư` or tone marks except
/// when typed without diacritics, which does not contain English function words.
pub(crate) fn looks_english(text: &str) -> bool {
    if text.chars().any(|c| c.is_alphabetic() && !c.is_ascii()) {
        return false;
    }
    let words: Vec<String> = text
        .split(|c: char| !(c.is_ascii_alphabetic() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(|w| w.replace('\'', "").to_ascii_lowercase())
        .collect();
    let hits = words
        .iter()
        .filter(|w| ENGLISH_WORDS.contains(&w.as_str()))
        .count();
    hits >= 1 && hits * 10 >= words.len() * 3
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
    fn english_text_is_told_from_vietnamese() {
        use super::looks_english as e;
        assert!(e("What's the weather like in Hanoi today?"));
        assert!(e("Please open the browser"));
        assert!(e("Thanks"));
        // Vietnamese letters or tone marks: never English.
        assert!(!e("Thời tiết ở Hà Nội hôm nay thế nào?"));
        assert!(!e("What is the thời tiết"));
        // Vietnamese typed without diacritics has no English function words.
        assert!(!e("toi muon biet thoi tiet ha noi hom nay"));
        assert!(!e(""));
        assert!(!e("12345 ..."));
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
        // Vietnamese names kept in an English "translation" are a tell; one accent is not.
        assert!(super::looks_poor_fit(
            "The weather in Hà Nội today is how?",
            Some("en")
        ));
        assert!(!super::looks_poor_fit("Let's meet at the café", Some("en")));
        assert!(!super::looks_poor_fit("Thời tiết hôm nay", Some("vi")));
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
        assert!(super::needs_second_opinion(&pass("hello", 0.54, false)));
        assert!(!super::needs_second_opinion(&pass("hello", 0.55, false)));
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
            normalize_languages(&v(&["EN", " vi ", "en"])),
            v(&["en", "vi"])
        );
        assert!(normalize_languages(&v(&["en", "auto"])).is_empty());
        assert_eq!(
            normalize_languages(&v(&["e\0n", "english", "fr"])),
            v(&["fr"])
        );
    }

    #[test]
    fn picks_best_allowed_language() {
        // id 0=en, 1=vi, 2=zh, 3=de
        let ids = |c: &str| ["en", "vi", "zh", "de"].iter().position(|x| *x == c);
        let probs = [0.10, 0.25, 0.05, 0.60];
        // de is the global winner but not allowed.
        assert_eq!(
            pick_language(&probs, &v(&["en", "vi"]), ids).as_deref(),
            Some("vi")
        );
        assert_eq!(
            pick_language(&probs, &v(&["en", "de"]), ids).as_deref(),
            Some("de")
        );
        assert_eq!(pick_language(&probs, &v(&["xx"]), ids), None);
        assert_eq!(pick_language(&[], &v(&["en"]), ids), None);
        assert_eq!(
            pick_language(&[f32::NAN, 0.1], &v(&["en", "vi"]), ids).as_deref(),
            Some("vi")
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
