//! Local detection of "end the conversation" utterances.
//!
//! "Stop", "thanks", "that's all" and friends are recognised on the transcript before the model
//! is called, so they are instant and free. Matching is on the *whole* utterance: after
//! normalisation (lower case, punctuation removed) it must have at most [`MAX_WORDS`] words and
//! equal one of the configured phrases, so "stop the timer" still goes to the model.
//!
//! Being addressed does not change the meaning, so a leading "hey javis" / "okay" and a
//! trailing "javis" or "please" are ignored on both sides of the comparison: "Okay, thanks
//! Javis." is a "thanks".

/// The longest utterance (after normalisation) that can be an end phrase.
pub const MAX_WORDS: usize = 4;

/// The assistant's name as the recogniser might spell it.
const NAMES: [&str; 2] = ["javis", "jarvis"];
/// Words that may open an utterance addressed to the assistant ("hey javis, ...").
const GREETINGS: [&str; 4] = ["hey", "hi", "ok", "okay"];
/// Filler in front of a closing phrase ("okay thanks", "great thanks").
const FILLERS: [&str; 7] = ["ok", "okay", "alright", "great", "cool", "perfect", "right"];

/// How a conversation was ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndIntent {
    /// The user said thank you: answer with a short "You're welcome." and stand by.
    Thanks,
    /// Any other end phrase ("stop", "that's all", ...): stand by quietly.
    Quiet,
}

/// Lower-case `text`, drop apostrophes (so "that's" becomes "thats"), turn all other
/// punctuation into word breaks and split into words.
pub fn normalize(text: &str) -> Vec<String> {
    let mut cleaned = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\'' | '\u{2019}' | '\u{2018}' | '`' | '\u{02BC}' => {}
            c if c.is_alphanumeric() => cleaned.extend(c.to_lowercase()),
            _ => cleaned.push(' '),
        }
    }
    cleaned.split_whitespace().map(str::to_owned).collect()
}

/// The words that matter for matching: addressing and politeness removed.
fn core_words(words: Vec<String>, names: &[String]) -> Vec<String> {
    let is_name = |w: &str| NAMES.contains(&w) || names.iter().any(|n| n == w);
    let mut words = words;
    // Leading: "hey javis", "javis", "okay"...
    loop {
        let drop = match words.as_slice() {
            [first, second, ..] if GREETINGS.contains(&first.as_str()) && is_name(second) => 2,
            [first, ..] if is_name(first) => 1,
            [first, _, ..] if FILLERS.contains(&first.as_str()) => 1,
            _ => 0,
        };
        if drop == 0 {
            break;
        }
        words.drain(..drop);
    }
    // Trailing: "thanks javis", "stop please".
    loop {
        match words.as_slice() {
            [_, .., last] if is_name(last) || last == "please" => {
                words.pop();
            }
            _ => break,
        }
    }
    words
}

/// The configured end phrases, normalised once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EndPhrases {
    phrases: Vec<Vec<String>>,
    /// Extra spellings of the assistant's name (the last word of the wake phrase).
    names: Vec<String>,
}

impl EndPhrases {
    /// Normalise `phrases`. `wake_phrase` contributes its last word as a name, so a custom
    /// wake word ("hey computer") is ignored in the same places "javis" is.
    pub fn new(phrases: &[String], wake_phrase: &str) -> Self {
        let names: Vec<String> = normalize(wake_phrase)
            .into_iter()
            .last()
            .into_iter()
            .collect();
        let phrases = phrases
            .iter()
            .map(|p| core_words(normalize(p), &names))
            .filter(|p| !p.is_empty() && p.len() <= MAX_WORDS)
            .collect();
        Self { phrases, names }
    }

    /// Is `transcript` an end phrase, and which kind?
    pub fn classify(&self, transcript: &str) -> Option<EndIntent> {
        let words = normalize(transcript);
        // Allow for the greeting and name that `core_words` removes.
        if words.is_empty() || words.len() > MAX_WORDS + 3 {
            return None;
        }
        let core = core_words(words, &self.names);
        if core.is_empty() || core.len() > MAX_WORDS || !self.phrases.contains(&core) {
            return None;
        }
        Some(if is_thanks(&core) {
            EndIntent::Thanks
        } else {
            EndIntent::Quiet
        })
    }
}

/// Is this a thank-you ("thanks", "thank you very much", "many thanks", "cảm ơn")?
fn is_thanks(words: &[String]) -> bool {
    // Vietnamese: "cảm ơn" / "cám ơn", also as a recogniser writes it without the marks.
    let vietnamese = words.windows(2).any(|pair| {
        matches!(pair[0].as_str(), "cảm" | "cám" | "cam") && matches!(pair[1].as_str(), "ơn" | "on")
    });
    vietnamese
        || words
            .iter()
            .any(|w| w == "thanks" || w == "thank" || w == "thx")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phrases() -> EndPhrases {
        EndPhrases::new(
            &javis_core::config::AssistantConfig::default().end_phrases,
            "hey javis",
        )
    }

    #[test]
    fn normalisation_lowercases_and_strips_punctuation() {
        assert_eq!(normalize("Thanks, Javis!"), ["thanks", "javis"]);
        assert_eq!(normalize("That's all."), ["thats", "all"]);
        assert_eq!(normalize("That\u{2019}s all"), ["thats", "all"]);
        assert_eq!(normalize("never-mind"), ["never", "mind"]);
        assert_eq!(normalize("  ...  "), Vec::<String>::new());
        assert_eq!(normalize("ÉCOUTE"), ["écoute"]);
    }

    #[test]
    fn whole_utterance_matches() {
        let p = phrases();
        for quiet in [
            "Stop.",
            "stop",
            "Cancel!",
            "Never mind.",
            "Nevermind",
            "That's all.",
            "That is all",
            "Goodbye",
            "Bye!",
            "Stop listening",
            "Go to sleep",
        ] {
            assert_eq!(p.classify(quiet), Some(EndIntent::Quiet), "{quiet}");
        }
        for thanks in ["Thank you.", "Thanks!", "thank you javis", "Thanks, Javis."] {
            assert_eq!(p.classify(thanks), Some(EndIntent::Thanks), "{thanks}");
        }
    }

    #[test]
    fn longer_requests_still_reach_the_model() {
        let p = phrases();
        for request in [
            "stop the timer",
            "cancel my meeting at three",
            "thanks for the weather, what about tomorrow",
            "what is the stop word",
            "that's all very well but what about Paris",
            "",
            "   ",
        ] {
            assert_eq!(p.classify(request), None, "{request}");
        }
    }

    #[test]
    fn being_addressed_or_polite_does_not_change_the_meaning() {
        let p = phrases();
        assert_eq!(p.classify("Hey Javis, stop"), Some(EndIntent::Quiet));
        assert_eq!(p.classify("Javis, that's all"), Some(EndIntent::Quiet));
        assert_eq!(p.classify("Okay, thanks Javis."), Some(EndIntent::Thanks));
        assert_eq!(p.classify("great thanks"), Some(EndIntent::Thanks));
        assert_eq!(p.classify("stop please"), Some(EndIntent::Quiet));
        assert_eq!(p.classify("Jarvis stop"), Some(EndIntent::Quiet));
    }

    #[test]
    fn a_bare_filler_or_name_is_not_an_end_phrase() {
        let p = phrases();
        assert_eq!(p.classify("okay"), None);
        assert_eq!(p.classify("Javis"), None);
        assert_eq!(p.classify("hey javis"), None);
        assert_eq!(p.classify("please"), None);
    }

    #[test]
    fn custom_phrases_and_wake_names() {
        let p = EndPhrases::new(
            &["Enough!".to_owned(), "thank you so much".to_owned()],
            "hey computer",
        );
        assert_eq!(p.classify("enough"), Some(EndIntent::Quiet));
        assert_eq!(
            p.classify("Thank you so much, computer"),
            Some(EndIntent::Thanks)
        );
        assert_eq!(p.classify("stop"), None);
    }

    #[test]
    fn vietnamese_thanks_is_a_thank_you_and_other_vietnamese_phrases_are_quiet() {
        let p = EndPhrases::new(
            &[
                "cảm ơn".to_owned(),
                "cám ơn bạn".to_owned(),
                "cảm ơn javis".to_owned(),
                "tạm biệt".to_owned(),
                "dừng lại".to_owned(),
            ],
            "hey javis",
        );
        for thanks in [
            "Cảm ơn.",
            "cám ơn bạn!",
            "Cảm ơn, Javis.",
            "Hey Javis, cảm ơn",
        ] {
            assert_eq!(p.classify(thanks), Some(EndIntent::Thanks), "{thanks}");
        }
        for quiet in ["Tạm biệt.", "dừng lại", "Javis, dừng lại"] {
            assert_eq!(p.classify(quiet), Some(EndIntent::Quiet), "{quiet}");
        }
        assert_eq!(p.classify("cảm ơn vì tất cả những điều đó"), None);
    }

    #[test]
    fn unusable_configured_phrases_are_ignored() {
        let p = EndPhrases::new(
            &[
                String::new(),
                "!!!".to_owned(),
                "this phrase is far too long to ever match".to_owned(),
            ],
            "hey javis",
        );
        assert_eq!(
            p,
            EndPhrases {
                phrases: Vec::new(),
                names: vec!["javis".into()]
            }
        );
        assert_eq!(p.classify("stop"), None);
    }
}
