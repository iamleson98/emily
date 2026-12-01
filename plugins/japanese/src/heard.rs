//! Telling an attempt from a question during a drill, from the transcript and the length of the
//! audio. Cheap and synchronous ([`emily_plugin::Plugin::claims`] runs it).
//!
//! The recogniser often writes short Japanese as English ("E." for い, "Sir." for し), so the
//! transcript is only used to recognise commands and questions; the attempt itself is graded
//! from the audio.

use crate::drill::{Command, DrillItem};
use crate::score::ctc;

/// What the learner's turn was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    /// An attempt at the current item.
    Attempt,
    /// A drill command.
    Command(Command),
    /// Anything else: a question or a request for the model.
    Other,
}

const AGAIN: [&str; 12] = [
    "again",
    "repeat",
    "repeat that",
    "repeat please",
    "say it again",
    "say that again",
    "one more time",
    "once more",
    "come again",
    "pardon",
    "sorry",
    "what",
];
const SLOWER: [&str; 6] = [
    "slower",
    "slowly",
    "slow down",
    "more slowly",
    "say it slowly",
    "say it slower",
];
const SKIP: [&str; 6] = ["skip", "skip it", "next", "next one", "move on", "pass"];
const DONT_KNOW: [&str; 33] = [
    "i don't know",
    "i dont know",
    "i do not know",
    "don't know",
    "dont know",
    "no idea",
    "no clue",
    "not sure",
    "i'm not sure",
    "im not sure",
    "i don't remember",
    "i dont remember",
    "i do not remember",
    "don't remember",
    "dont remember",
    "i can't remember",
    "i cant remember",
    "i cannot remember",
    "can't remember",
    "cant remember",
    "i don't recognize",
    "i don't recognise",
    "i dont recognize",
    "i dont recognise",
    "don't recognize",
    "don't recognise",
    "i forgot",
    "forgot",
    "tell me",
    "i give up",
    "give up",
    "i have no idea",
    "i've no idea",
];

/// Phrases that may start a longer sentence ("I give up. Sorry because I don't know the
/// shape."). Not "i forgot", "forgot" or "tell me": those start many real questions.
const DONT_KNOW_OPENERS: [&str; 6] = [
    "i don't know",
    "i don't remember",
    "i can't remember",
    "i give up",
    "i don't recognize",
    "no idea",
];

/// Words that open a question. After a don't-know phrase they hand the sentence to the model
/// ("I don't know why it is different"), except "how to" ("I don't know how to read it").
const QUESTION_WORDS: [&str; 7] = ["why", "how", "what", "where", "which", "when", "who"];

/// Words that mark a sentence for the model rather than an attempt. Words that are also kana
/// readings (no, me, hi, you, i, e, o, see, more...) are not here. A word with an apostrophe
/// ("don't", "it's") also marks a sentence: no kana is written that way.
const NOT_ATTEMPT: &[&str] = &[
    "emily",
    "let",
    "lets",
    "let's",
    "can",
    "could",
    "would",
    "should",
    "why",
    "how",
    "what",
    "when",
    "where",
    "which",
    "who",
    "is",
    "are",
    "does",
    "do",
    "did",
    "mean",
    "means",
    "meaning",
    "explain",
    "tell",
    "want",
    "wanna",
    "stop",
    "practice",
    "practise",
    "yes",
    "yeah",
    "yep",
    "okay",
    "ok",
    "sure",
    "thanks",
    "thank",
    "please",
    "wait",
    "japanese",
    "english",
    "the",
    "this",
    "that",
    "those",
    "these",
    "about",
    "sound",
    "word",
    "think",
    "understand",
    "remember",
    "forget",
    "forgot",
    "because",
    "really",
    "just",
    "maybe",
    "hard",
    "difficult",
    "confused",
    "sorry",
    "again",
    "help",
    "shape",
    "character",
    "characters",
    "letter",
    "letters",
];

/// Leading fillers dropped before matching a command.
const FILLERS: [&str; 7] = ["hey", "emily", "okay", "ok", "um", "uh", "so"];

/// Lowercase words of `text` (letters, digits and apostrophes).
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('’', "'")
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn has_japanese(text: &str) -> bool {
    text.chars()
        .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

/// Spelling variants of the openers: "dont", "recognise", "cant".
fn normal_word(w: &str) -> &str {
    match w {
        "dont" => "don't",
        "cant" => "can't",
        "recognise" => "recognize",
        other => other,
    }
}

/// Does the sentence start with a don't-know phrase and say nothing for the model? Leading
/// "sorry"/"well"/"hmm" are skipped. A '?' anywhere, or a question word straight after the
/// phrase ("I don't know why it's different"), leaves it for the model. "How to" is fine:
/// "I don't know how to recognize the character" is still "I don't know".
fn starts_with_dont_know(core: &[&str], text: &str) -> bool {
    if text.contains('?') {
        return false;
    }
    let skip = core
        .iter()
        .take_while(|w| ["sorry", "well", "hmm", "oh"].contains(*w))
        .count();
    let rest: Vec<&str> = core[skip..].iter().map(|w| normal_word(w)).collect();
    // "I do not know" / "I do not remember" are "don't" written out.
    let rest: Vec<&str> = match rest.as_slice() {
        ["i", "do", "not", tail @ ..] => ["i", "don't"]
            .into_iter()
            .chain(tail.iter().copied())
            .collect(),
        _ => rest,
    };
    for opener in DONT_KNOW_OPENERS {
        let n = opener.split(' ').count();
        if rest.len() >= n && rest[..n].iter().copied().eq(opener.split(' ')) {
            return match rest.get(n) {
                Some(w) if QUESTION_WORDS.contains(w) => {
                    *w == "how" && rest.get(n + 1) == Some(&"to")
                }
                _ => true,
            };
        }
    }
    false
}

/// The longest an attempt at `item` lasts, in seconds (generous: learners are slow, and may
/// say it twice).
fn max_seconds(item: &DrillItem) -> f32 {
    let moras = ctc::moras(&ctc::to_hiragana(&item.kana)).len() as f32;
    2.0 + 0.6 * moras
}

/// Below this transcript confidence the words are not trusted: a short sound that was heard as
/// something else (Whisper's "Thank you.") is an attempt, not a question for the model.
const MIN_CONFIDENCE: f32 = 0.5;

/// Classify a turn: `text` as recognised (with its `confidence`, if known), `seconds` of speech,
/// during a drill on `item`.
pub fn classify(text: &str, confidence: Option<f32>, seconds: f32, item: &DrillItem) -> Heard {
    let all = words(text);
    let start = all
        .iter()
        .position(|w| !FILLERS.contains(&w.as_str()))
        .unwrap_or(all.len());
    let mut core: Vec<&str> = all[start..].iter().map(String::as_str).collect();
    if core.last() == Some(&"please") && core.len() > 1 {
        core.pop();
    }
    let phrase = core.join(" ");
    for (list, command) in [
        (&AGAIN[..], Command::Again),
        (&SLOWER[..], Command::Slower),
        (&SKIP[..], Command::Skip),
        (&DONT_KNOW[..], Command::DontKnow),
    ] {
        if list.contains(&phrase.as_str()) {
            return Heard::Command(command);
        }
    }
    if starts_with_dont_know(&core, text) {
        return Heard::Command(Command::DontKnow);
    }
    if seconds > max_seconds(item) {
        return Heard::Other;
    }
    if confidence.is_some_and(|c| c < MIN_CONFIDENCE) {
        return Heard::Attempt;
    }
    if has_japanese(text) {
        return Heard::Attempt;
    }
    if all.is_empty() {
        // Nothing recognised but there was speech: let the scorer listen.
        return Heard::Attempt;
    }
    let romaji = item.romaji.to_lowercase();
    if all.contains(&romaji) {
        return Heard::Attempt;
    }
    let moras = ctc::moras(&ctc::to_hiragana(&item.kana)).len();
    let limit = (moras + 2).max(4);
    let english = |w: &String| w.contains('\'') || NOT_ATTEMPT.contains(&w.as_str());
    if all.len() <= limit && !all.iter().any(english) {
        return Heard::Attempt;
    }
    Heard::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str, romaji: &str) -> DrillItem {
        DrillItem {
            key: text.into(),
            text: text.into(),
            kana: text.into(),
            romaji: romaji.into(),
            meaning: None,
            hint: None,
            fresh: false,
            tones: None,
        }
    }

    #[test]
    fn what_the_recogniser_wrote_for_real_attempts_counts_as_attempts() {
        // From a real session: い, う, え heard as "E.", し as "Sir.", あ as "Ah?".
        for (text, target, romaji) in [
            ("E.", "い", "i"),
            ("Sir.", "し", "shi"),
            ("Ah?", "あ", "a"),
            ("K.", "く", "ku"),
            ("Konnawa. Konnawa.", "こんばんは", "konbanwa"),
            ("No.", "の", "no"),
            ("I", "い", "i"),
            ("おはよう", "おはよう", "ohayou"),
            ("", "あ", "a"),
        ] {
            assert_eq!(
                classify(text, Some(0.9), 0.6, &item(target, romaji)),
                Heard::Attempt,
                "{text}"
            );
        }
    }

    #[test]
    fn questions_and_requests_go_to_the_model() {
        let target = item("し", "shi");
        for text in [
            "Hey wait Emily, what is those sounds?",
            "Can you show me the shape?",
            "Let's stop.",
            "Yes.",
            "Okay.",
            "What does it mean?",
            "Huh, why is it different from English and the other letters I know",
            "I forgot the shape.",
            "It's hard.",
            "Sorry, again?",
        ] {
            assert_eq!(
                classify(text, Some(0.9), 1.0, &target),
                Heard::Other,
                "{text}"
            );
        }
        // Long speech is never an attempt at a single kana.
        assert_eq!(
            classify("sa shi su se so", Some(0.2), 6.0, &target),
            Heard::Other
        );
    }

    #[test]
    fn commands_are_recognised_with_fillers() {
        let target = item("い", "i");
        assert_eq!(
            classify("Again.", Some(0.9), 0.5, &target),
            Heard::Command(Command::Again)
        );
        assert_eq!(
            classify("Emily, say it again please.", Some(0.9), 1.5, &target),
            Heard::Command(Command::Again)
        );
        assert_eq!(
            classify("Slower.", Some(0.9), 0.5, &target),
            Heard::Command(Command::Slower)
        );
        assert_eq!(
            classify("Move on.", Some(0.9), 0.5, &target),
            Heard::Command(Command::Skip)
        );
        assert_eq!(
            classify("I don't know.", Some(0.9), 0.8, &target),
            Heard::Command(Command::DontKnow)
        );
        assert_eq!(
            classify("Um, I don’t know", Some(0.9), 0.8, &target),
            Heard::Command(Command::DontKnow)
        );
    }

    #[test]
    fn a_sentence_that_starts_with_dont_know_reveals() {
        let target = item("た", "ta");
        for text in [
            // From real sessions.
            "Hey, I don't remember.",
            "I give up. Sorry because I don't know how to recognize the character.",
            "I give up. Sorry, I don't know the shape.",
            "I don't know the face of the character.",
            "Sorry, I can't remember",
            "I do not know",
            "I don't recognise this one",
            "No clue.",
            "Not sure.",
            "I dont remember",
        ] {
            assert_eq!(
                classify(text, Some(0.9), 4.0, &target),
                Heard::Command(Command::DontKnow),
                "{text}"
            );
        }
        for text in [
            "I don't know why it's different?",
            "I don't know why it's different",
            "I don't know, what is this sound",
            "I forgot the shape.",
        ] {
            assert_eq!(
                classify(text, Some(0.9), 3.0, &target),
                Heard::Other,
                "{text}"
            );
        }
    }

    #[test]
    fn a_garbled_low_confidence_transcript_is_an_attempt_not_a_question() {
        let target = item("あ", "a");
        assert_eq!(
            classify("Thank you.", Some(0.3), 0.6, &target),
            Heard::Attempt
        );
        assert_eq!(
            classify("Thank you.", Some(0.9), 0.6, &target),
            Heard::Other
        );
        assert_eq!(
            classify("Again.", Some(0.3), 0.6, &target),
            Heard::Command(Command::Again)
        );
        assert_eq!(
            classify("Thank you.", Some(0.3), 9.0, &target),
            Heard::Other
        );
    }
}
