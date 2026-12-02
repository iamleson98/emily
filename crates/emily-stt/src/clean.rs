//! Post-processing of raw whisper output.

use std::sync::LazyLock;

use regex::Regex;

/// Bracketed non-speech annotations: `[BLANK_AUDIO]`, `(music)`, `*sigh*`, `<noise>`, and music
/// note runs. Inner text is capped so long genuine parentheticals survive.
static MARKERS: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\[[^\]]{0,60}\]|\([^)]{0,60}\)|\*[^*\n]{1,40}\*|<[^>]{1,40}>|[♪♫♬]+").ok()
});

/// Phrases whisper tends to hallucinate on silence or noise (normalized: lowercase, words only).
const HALLUCINATIONS: &[&str] = &[
    "thank you",
    "thank you very much",
    "thank you so much",
    "thanks for watching",
    "thank you for watching",
    "thank you so much for watching",
    "thanks for watching and see you next time",
    "please subscribe",
    "please subscribe to my channel",
    "subtitles by the amara org community",
    "subtitles by the amara org",
    "closed captioning",
    "closed captioning by",
    "captions by",
    "you",
];

/// Audio shorter than this is treated as "short" by [`clean_transcript`].
pub(crate) const SHORT_AUDIO_SECS: f32 = 4.0;

/// Lowercase and keep only alphanumeric words, joined by single spaces.
fn normalize(text: &str) -> String {
    text.split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// True if `text` consists solely of one or more known hallucinated phrases.
fn is_hallucination(text: &str) -> bool {
    let mut rest = normalize(text);
    if rest.is_empty() {
        return false;
    }
    // Longest phrases first so "thank you for watching" is not eaten as "thank you" + junk.
    let mut phrases: Vec<&str> = HALLUCINATIONS.to_vec();
    phrases.sort_by_key(|p| std::cmp::Reverse(p.len()));
    'outer: while !rest.is_empty() {
        for p in &phrases {
            if rest == *p {
                return true;
            }
            if let Some(tail) = rest.strip_prefix(p).and_then(|t| t.strip_prefix(' ')) {
                rest = tail.to_owned();
                continue 'outer;
            }
        }
        return false;
    }
    true
}

/// Core cleaner. `short_audio` enables the silence-hallucination filter.
pub(crate) fn clean(raw: &str, short_audio: bool) -> String {
    let stripped = match MARKERS.as_ref() {
        Some(re) => re.replace_all(raw, " "),
        None => raw.into(),
    };
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    // Leftover lone punctuation (e.g. "- ." after marker removal) is not speech.
    if !collapsed.chars().any(char::is_alphanumeric) {
        return String::new();
    }
    // whisper sometimes echoes the glossary prompt back instead of transcribing.
    if collapsed.to_lowercase().starts_with("glossary:") {
        return String::new();
    }
    if short_audio && is_hallucination(&collapsed) {
        return String::new();
    }
    collapsed
}

/// Cleans whisper output: trims, collapses whitespace, drops non-speech markers like
/// `[BLANK_AUDIO]` and `(music)`, and drops well-known silence hallucinations ("Thank you.",
/// "Thanks for watching!") when that is all the transcript says. Assumes the audio was short;
/// see [`clean_transcript_for`] to supply the real duration. Returns `""` if nothing is left.
pub fn clean_transcript(raw: &str) -> String {
    clean(raw, true)
}

/// Like [`clean_transcript`], but only applies the hallucination filter when the audio was
/// shorter than a few seconds, since "Thank you." after a long utterance is probably genuine.
pub fn clean_transcript_for(raw: &str, audio_secs: f32) -> String {
    clean(raw, audio_secs < SHORT_AUDIO_SECS)
}

/// Collapse decoder repetition loops, a known whisper failure on unclear audio:
/// "What is the price? What is the price? What is the price?" → "What is the price?".
///
/// Removes any phrase of 3 or more words immediately repeated one or more times (case- and
/// punctuation-insensitive), keeping the first occurrence. Returns the text and whether a loop
/// was found, which callers treat as a sign of low recognition confidence.
pub fn collapse_repeats(text: &str) -> (String, bool) {
    let words: Vec<&str> = text.split_whitespace().collect();
    let key = |w: &str| -> String {
        w.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let keys: Vec<String> = words.iter().map(|w| key(w)).collect();
    let mut out: Vec<&str> = Vec::with_capacity(words.len());
    let mut out_keys: Vec<&str> = Vec::with_capacity(words.len());
    let mut found = false;
    let mut i = 0;
    while i < words.len() {
        // Does words[i..] start with a repeat of the last n output words (n >= 3)?
        let mut skipped = false;
        let max_n = out_keys.len().min(words.len() - i);
        for n in (3..=max_n).rev() {
            let tail = &out_keys[out_keys.len() - n..];
            if keys[i..i + n]
                .iter()
                .map(String::as_str)
                .eq(tail.iter().copied())
            {
                i += n;
                found = true;
                skipped = true;
                break;
            }
        }
        if !skipped {
            out.push(words[i]);
            out_keys.push(&keys[i]);
            i += 1;
        }
    }
    (out.join(" "), found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_repetition_loops() {
        let (t, found) = collapse_repeats(
            "What is the stock price? What is the stock price? What is the stock price?",
        );
        assert_eq!(t, "What is the stock price?");
        assert!(found);
        let (t, found) =
            collapse_repeats("what is the weather like? What is the weather like? today");
        assert_eq!(t, "what is the weather like? today");
        assert!(found);
        // Short legitimate repeats are kept.
        let (t, found) = collapse_repeats("no no no, I said yes");
        assert_eq!(t, "no no no, I said yes");
        assert!(!found);
        let (t, found) = collapse_repeats("Set a timer for ten minutes please");
        assert_eq!(t, "Set a timer for ten minutes please");
        assert!(!found);
    }

    #[test]
    fn trims_and_collapses_whitespace() {
        assert_eq!(clean_transcript("  hello \n  world\t! "), "hello world !");
        assert_eq!(
            clean_transcript("What's   the weather?"),
            "What's the weather?"
        );
    }

    #[test]
    fn empty_and_whitespace_only() {
        assert_eq!(clean_transcript(""), "");
        assert_eq!(clean_transcript("   \n\t "), "");
    }

    #[test]
    fn drops_bracketed_markers() {
        assert_eq!(clean_transcript("[BLANK_AUDIO]"), "");
        assert_eq!(clean_transcript(" [BLANK_AUDIO] "), "");
        assert_eq!(clean_transcript("(music)"), "");
        assert_eq!(clean_transcript("[Music] (applause) *sigh*"), "");
        assert_eq!(clean_transcript("♪ ♪"), "");
        assert_eq!(clean_transcript("<noise>"), "");
    }

    #[test]
    fn strips_markers_inside_speech() {
        assert_eq!(
            clean_transcript("Open [BLANK_AUDIO] the door"),
            "Open the door"
        );
        assert_eq!(
            clean_transcript("set a timer (coughs) for ten minutes"),
            "set a timer for ten minutes"
        );
    }

    #[test]
    fn keeps_long_parentheticals() {
        let long = "(this is a rather long aside that is certainly meant to be preserved as real speech content)";
        assert_eq!(clean_transcript(long), long);
    }

    #[test]
    fn drops_known_hallucinations() {
        for s in [
            "Thank you.",
            "thank you",
            "Thanks for watching!",
            "Thank you for watching.",
            "Thank you. Thank you.",
            "Thank you very much.",
            "Please subscribe!",
            "Subtitles by the Amara.org community",
            "You",
            "[BLANK_AUDIO] Thank you.",
        ] {
            assert_eq!(clean_transcript(s), "", "{s:?} should be dropped");
        }
    }

    #[test]
    fn keeps_real_speech_containing_hallucination_words() {
        assert_eq!(
            clean_transcript("Thank you for the reminder."),
            "Thank you for the reminder."
        );
        assert_eq!(
            clean_transcript("Thank you, what is the time?"),
            "Thank you, what is the time?"
        );
        assert_eq!(clean_transcript("Are you there?"), "Are you there?");
        assert_eq!(clean_transcript("you are great"), "you are great");
    }

    #[test]
    fn long_audio_keeps_thank_you() {
        assert_eq!(clean_transcript_for("Thank you.", 1.5), "");
        assert_eq!(clean_transcript_for("Thank you.", 12.0), "Thank you.");
        // Markers are removed regardless of duration.
        assert_eq!(clean_transcript_for("[BLANK_AUDIO]", 30.0), "");
    }

    #[test]
    fn drops_echoed_glossary_prompt() {
        assert_eq!(clean_transcript("Glossary: Tokio, NVDA."), "");
        assert_eq!(
            clean_transcript_for("glossary: Tokio, NVDA. what is", 30.0),
            ""
        );
        assert_eq!(clean_transcript("Glossary:"), "");
        // The word elsewhere is fine.
        assert_eq!(
            clean_transcript("Make a glossary: of terms"),
            "Make a glossary: of terms"
        );
    }

    #[test]
    fn punctuation_only_is_empty() {
        assert_eq!(clean_transcript("..."), "");
        assert_eq!(clean_transcript("[MUSIC] - ."), "");
    }

    #[test]
    fn non_ascii_survives() {
        assert_eq!(clean_transcript("  Xin chào   bạn "), "Xin chào bạn");
        assert_eq!(clean_transcript("今日の天気は？"), "今日の天気は？");
    }

    #[test]
    fn normalize_handles_apostrophes() {
        assert_eq!(normalize("Don't STOP!"), "don't stop");
    }
}
