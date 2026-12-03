//! Telling an attempt from a question during a drill, from the transcript and the length of the
//! audio. Cheap and synchronous ([`emily_plugin::Plugin::claims`] runs it).
//!
//! The recogniser often writes short Japanese as English ("E." for い, "Sir." for し), so the
//! transcript is only used to recognise commands and questions; the attempt itself is graded
//! from the audio. A short reply written as plain English ("Okay.", "Thank you.") may really be
//! a kana too: it is [`Heard::Unsure`], and the scorer decides.

use crate::engine::{Command, DrillItem};
use crate::grading::text::{self, Judged};
use crate::score::ctc;

/// What the learner's turn was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    /// An attempt at the current item.
    Attempt,
    /// A drill command.
    Command(Command),
    /// A short reply the recogniser wrote as English, like "Okay." or "Thank you.", which may
    /// really be the kana; the scorer decides.
    Unsure,
    /// A one-word command that is also a sound the learner may have said ("What." for ふ, "Next."
    /// for ね): the scorer decides. If the audio sounds right for the item it was an attempt,
    /// otherwise the command is run.
    CommandOrAttempt(Command),
    /// Anything else: a question or a request for the model.
    Other,
}

/// One-word commands that Whisper also writes for a short kana, and the command each one is.
const AMBIGUOUS: [(&str, Command); 4] = [
    ("what", Command::Again),
    ("sorry", Command::Again),
    ("next", Command::Skip),
    ("pass", Command::Skip),
];

/// Words Whisper writes for a short kana that are not commands ("Who." for ふ): the scorer
/// decides, and a wrong one goes down the normal miss ladder.
const AMBIGUOUS_SOUNDS: [&str; 3] = ["who", "here", "he"];

/// A command word this short (in seconds of speech) may really be a kana: longer is a command.
const AMBIGUOUS_SECS: f32 = 1.2;

/// What a learner says after a finished set to ask for another one.
const MORE: [&str; 13] = [
    "more",
    "more please",
    "continue",
    "next",
    "next set",
    "next one",
    "yes",
    "yeah",
    "yep",
    "ok",
    "okay",
    "go on",
    "keep going",
];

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

/// Words that mean the learner is really talking to Emily, even in a reply of one or two words.
const SENTENCE_WORDS: &[&str] = &[
    "emily",
    "let",
    "lets",
    "can",
    "could",
    "would",
    "should",
    "why",
    "how",
    "when",
    "where",
    "which",
    "who",
    "mean",
    "means",
    "meaning",
    "explain",
    "tell",
    "want",
    "wanna",
    "stop",
    "wait",
    "hold",
    "moment",
    "help",
    "practice",
    "practise",
    "japanese",
    "english",
    "word",
    "sound",
    "shape",
    "character",
    "characters",
    "letter",
    "letters",
    "understand",
    "remember",
    "forget",
    "forgot",
    "difficult",
    "confused",
    "sorry",
    "again",
];

/// Leading fillers dropped before matching a command.
const FILLERS: [&str; 7] = ["hey", "emily", "okay", "ok", "um", "uh", "so"];

/// The words of `text` after the leading fillers and before a final "please". If everything is
/// a filler ("Okay."), the last word stays: it is the answer.
fn core_words(text: &str) -> String {
    let all = words(text);
    let start = all
        .iter()
        .position(|w| !FILLERS.contains(&w.as_str()))
        .unwrap_or_else(|| all.len().saturating_sub(1));
    let mut core: Vec<&str> = all[start..].iter().map(String::as_str).collect();
    if core.last() == Some(&"please") && core.len() > 1 {
        core.pop();
    }
    core.join(" ")
}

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
    max_seconds_for(&item.kana)
}

/// The same for a target given as kana.
pub fn max_seconds_for(kana: &str) -> f32 {
    let moras = ctc::moras(&ctc::to_hiragana(kana)).len() as f32;
    2.0 + 0.6 * moras
}

/// Below this transcript confidence the words are not trusted: a short sound that was heard as
/// something else (Whisper's "Thank you.") is an attempt, not a question for the model.
const MIN_CONFIDENCE: f32 = 0.5;

/// Does this short turn ask for another set after one ended ("more", "continue", "yes",
/// "okay", "again")? Fillers are dropped like in [`classify`].
pub fn wants_more(text: &str) -> bool {
    more_kind(text).is_some()
}

/// What a learner asks for after a set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum More {
    /// Go on to the next set.
    Next,
    /// Practise the same set once more, as review.
    Again,
}

/// What they said "again" with.
const AGAIN_SET: [&str; 6] = [
    "again",
    "more practice",
    "practice again",
    "practice more",
    "same again",
    "one more time",
];

/// Words that alone are only a yes: after a turn for the model they do not ask for a set.
const WEAK_YES: [&str; 5] = ["yes", "yeah", "yep", "ok", "okay"];

/// Words of a short request for another set ("another one please", "more words").
const REQUEST_WORDS: [&str; 22] = [
    "more", "another", "next", "continue", "again", "one", "set", "sets", "word", "words", "kana",
    "please", "some", "give", "me", "let's", "do", "a", "the", "go", "on", "of",
];

/// A clear ask for another set ("more", "another one", "next word"), kept apart from a bare "yes"
/// or "okay": it still counts when other turns came between the set and the ask, as long as no
/// new practice started.
pub fn more_request(text: &str) -> Option<More> {
    let phrase = core_words(text);
    if let Some(kind) = more_kind(text)
        && !WEAK_YES.contains(&phrase.as_str())
    {
        return Some(kind);
    }
    let words: Vec<&str> = phrase.split(' ').filter(|w| !w.is_empty()).collect();
    let asks = words
        .iter()
        .any(|w| ["more", "another", "next", "again"].contains(w));
    (words.len() <= 5 && asks && words.iter().all(|w| REQUEST_WORDS.contains(w))).then(|| {
        if words.contains(&"again") {
            More::Again
        } else {
            More::Next
        }
    })
}

/// How a learner says that what Emily marked wrong was right.
const SAID_RIGHT: [&str; 14] = [
    "i said it right",
    "i said that right",
    "i said it correctly",
    "i said that correctly",
    "i said it correct",
    "i said right",
    "i said it right though",
    "i got it right",
    "i was right",
    "that was right",
    "that was correct",
    "it was right",
    "it was correct",
    "that was actually right",
];

/// Does the learner say they said it right ("No, I said it right")? A short statement only: a
/// question (a '?') or a longer sentence is for the model.
pub fn says_it_was_right(text: &str) -> bool {
    if text.contains('?') {
        return false;
    }
    let mut all = words(text);
    while all.first().is_some_and(|w| {
        [
            "no", "but", "hey", "emily", "um", "uh", "well", "yes", "actually",
        ]
        .contains(&w.as_str())
    }) {
        all.remove(0);
    }
    if all.last().map(String::as_str) == Some("please") {
        all.pop();
    }
    let phrase = all.join(" ");
    all.len() <= 6
        && SAID_RIGHT
            .iter()
            .any(|p| phrase == *p || phrase.starts_with(&format!("{p} ")))
}

/// Whether `text` asks for the next set or for the same one again; `None` for anything else.
pub fn more_kind(text: &str) -> Option<More> {
    let phrase = core_words(text);
    if AGAIN_SET.contains(&phrase.as_str()) {
        Some(More::Again)
    } else {
        MORE.contains(&phrase.as_str()).then_some(More::Next)
    }
}

/// A request about the learner's voice tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Voice {
    /// "Voice check": run the opt-in check.
    Check,
    /// "Stop the voice check": end the one that runs.
    Stop,
    /// "Reset my voice tuning": forget it.
    Reset,
}

/// The most words of a turn that asks about the voice tuning: longer is talking to the model.
const MAX_VOICE_WORDS: usize = 8;

/// Words that turn a mention of the voice check into something else ("no voice check, thanks",
/// "don't reset my voice tuning", "later").
const VOICE_NEGATIONS: [&str; 8] = [
    "no", "not", "don't", "dont", "never", "skip", "later", "without",
];

/// Whether `text` asks for the voice check ("voice check", "let's do the voice check"), to stop
/// the one that runs ("stop the voice check") or to forget the tuning ("reset my voice
/// tuning"); `None` for anything else: a question, a refusal ("no voice check", "don't reset
/// it"), or a mention in a longer sentence.
pub fn voice_request(text: &str) -> Option<Voice> {
    let all = words(text);
    if all.len() > MAX_VOICE_WORDS || text.contains('?') {
        return None;
    }
    let has = |w: &str| all.iter().any(|x| x == w);
    if VOICE_NEGATIONS.iter().any(|w| has(w)) || has("what") || has("why") || has("how") {
        return None;
    }
    let tuning = has("tuning") || has("calibration");
    if has("voice")
        && tuning
        && ["reset", "forget", "clear", "delete"]
            .iter()
            .any(|w| has(w))
    {
        return Some(Voice::Reset);
    }
    let check = all
        .windows(2)
        .any(|w| w[0] == "voice" && matches!(w[1].as_str(), "check" | "calibration"));
    if !check {
        return None;
    }
    if ["stop", "cancel", "end", "quit", "abort"]
        .iter()
        .any(|w| has(w))
    {
        return Some(Voice::Stop);
    }
    Some(Voice::Check)
}

/// What the learner answered to the offer of the voice check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// "Yes", "sure", "go ahead".
    Yes,
    /// "No thanks", "not now", "later".
    No,
}

/// Whether `text` accepts or declines the offer of the voice check. "Okay" is not a yes and a
/// bare "no" is not a no: both are also what a kana sounds like to the recogniser.
pub fn offer_answer(text: &str) -> Option<Offer> {
    if text.contains('?') {
        return None;
    }
    let phrase = words(text).join(" ");
    const YES: [&str; 9] = [
        "yes",
        "yeah",
        "yep",
        "sure",
        "please",
        "yes please",
        "sure please",
        "go ahead",
        "why not",
    ];
    const NO: [&str; 8] = [
        "nope",
        "no thanks",
        "no thank you",
        "not now",
        "not today",
        "maybe later",
        "later",
        "no not now",
    ];
    if YES.contains(&phrase.as_str()) {
        Some(Offer::Yes)
    } else {
        NO.contains(&phrase.as_str()).then_some(Offer::No)
    }
}

/// The learner's answer to "Did you get it?": `Some(true)` for yes, `Some(false)` for no.
pub fn self_report(text: &str) -> Option<bool> {
    const YES: [&str; 7] = ["yes", "yeah", "yep", "i did", "got it", "correct", "right"];
    const NO: [&str; 7] = [
        "no",
        "nope",
        "not really",
        "i didn't",
        "didn't",
        "i didnt",
        "wrong",
    ];
    let phrase = words(text).join(" ");
    if YES.contains(&phrase.as_str()) {
        Some(true)
    } else {
        NO.contains(&phrase.as_str()).then_some(false)
    }
}

/// Does the learner's short turn at a rule step look like an answer ("okay", "I understand")
/// and not a question for the model? Four words or fewer, no question mark, no question word.
pub fn is_acknowledgement(text: &str) -> bool {
    const QUESTION: [&str; 12] = [
        "what", "why", "how", "who", "when", "where", "which", "explain", "tell", "can", "could",
        "does",
    ];
    let all = words(text);
    // "Stop", "wait", "no", "I don't understand" are for the model; "I understand" is an answer.
    let talking = |w: &String| {
        QUESTION.contains(&w.as_str())
            || w.contains('\'')
            || matches!(w.as_str(), "no" | "not")
            || (w != "understand" && SENTENCE_WORDS.contains(&w.as_str()))
    };
    all.len() <= 4 && !text.contains('?') && !all.iter().any(talking)
}

/// The longest an English answer lasts, in words and in seconds of speech.
const MAX_ANSWER_WORDS: usize = 8;
const MAX_ANSWER_SECS: f32 = 8.0;

/// A turn during an English answer: a short reply with no question in it is the answer
/// (whatever it is; the grader decides), anything longer or a question is for the model.
fn english_answer(words: &[String], text: &str, seconds: f32) -> Heard {
    const QUESTION: [&str; 8] = [
        "what", "why", "how", "who", "when", "where", "explain", "can",
    ];
    let asks = text.contains('?')
        || words
            .first()
            .is_some_and(|w| QUESTION.contains(&w.as_str()));
    if seconds > MAX_ANSWER_SECS || words.len() > MAX_ANSWER_WORDS || asks {
        return Heard::Other;
    }
    Heard::Attempt
}

/// Classify a turn: `text` as recognised (with its `confidence`, if known), `seconds` of speech,
/// during a drill on `item`.
pub fn classify(text: &str, confidence: Option<f32>, seconds: f32, item: &DrillItem) -> Heard {
    // An English answer is an answer even when it reads like a command or a question in
    // Japanese ("no", "again", "who"): what the item means is not for the model.
    if item.kind.spec().in_english
        && text::judge(&item.accepted(), text, confidence) == Judged::Right
    {
        return Heard::Attempt;
    }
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
    if says_it_was_right(text) {
        return Heard::Command(Command::SaidRight);
    }
    if seconds < AMBIGUOUS_SECS
        && let Some((_, command)) = AMBIGUOUS.iter().find(|(word, _)| *word == phrase)
    {
        return Heard::CommandOrAttempt(*command);
    }
    if seconds < AMBIGUOUS_SECS && AMBIGUOUS_SOUNDS.contains(&phrase.as_str()) {
        return Heard::Unsure;
    }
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
    if item.kind.spec().in_english {
        return english_answer(&all, text, seconds);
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
    // One or two distinct plain words, nothing that sounds like talking to Emily: the
    // recogniser may have written the kana as English ("Okay." for け), so the scorer decides.
    let mut distinct: Vec<&String> = all.iter().collect();
    distinct.sort();
    distinct.dedup();
    if distinct.len() <= 2
        && !all
            .iter()
            .any(|w| w.contains('\'') || SENTENCE_WORDS.contains(&w.as_str()))
    {
        return Heard::Unsure;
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
            ..Default::default()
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
    fn a_short_english_reply_is_unsure_and_a_request_is_not() {
        let target = item("け", "ke");
        for text in ["Okay.", "Okay. Okay.", "That?", "Thank you."] {
            assert_eq!(
                classify(text, Some(0.9), 0.8, &target),
                Heard::Unsure,
                "{text}"
            );
        }
        assert_eq!(
            classify("Sir.", Some(0.9), 0.8, &item("し", "shi")),
            Heard::Attempt
        );
        for text in ["Is that K?", "Wait.", "Why?", "Stop."] {
            assert_eq!(
                classify(text, Some(0.9), 0.8, &target),
                Heard::Other,
                "{text}"
            );
        }
        assert_eq!(
            classify("What?", Some(0.9), 0.8, &target),
            Heard::CommandOrAttempt(Command::Again)
        );
        // Long audio is never a kana, whatever it was written as.
        assert_eq!(classify("Okay.", Some(0.9), 9.0, &target), Heard::Other);
    }

    #[test]
    fn questions_and_requests_go_to_the_model() {
        let target = item("し", "shi");
        for text in [
            "Hey wait Emily, what is those sounds?",
            "Can you show me the shape?",
            "Let's stop.",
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
    fn a_short_command_word_may_really_be_a_kana() {
        let target = item("ふ", "fu");
        for (text, command) in [
            ("What?", Command::Again),
            ("Sorry.", Command::Again),
            ("Next.", Command::Skip),
            ("Pass.", Command::Skip),
            ("Emily, next", Command::Skip),
        ] {
            assert_eq!(
                classify(text, Some(0.9), 0.9, &target),
                Heard::CommandOrAttempt(command),
                "{text}"
            );
        }
        // Sounds that are not commands: the scorer decides and the miss ladder applies.
        for text in ["Who.", "Here.", "He."] {
            assert_eq!(
                classify(text, Some(0.9), 0.9, &target),
                Heard::Unsure,
                "{text}"
            );
        }
        // A longer one is a command (or, for "who", a question), as before.
        assert_eq!(
            classify("Next.", Some(0.9), 1.5, &target),
            Heard::Command(Command::Skip)
        );
        assert_eq!(
            classify("What.", Some(0.9), 1.5, &target),
            Heard::Command(Command::Again)
        );
        assert_eq!(classify("Who.", Some(0.9), 1.5, &target), Heard::Other);
        // More than the one word is not ambiguous.
        assert_eq!(
            classify("What is this?", Some(0.9), 0.9, &target),
            Heard::Other
        );
    }

    #[test]
    fn a_short_yes_after_a_set_asks_for_more() {
        for text in [
            "More.",
            "More please",
            "Continue",
            "Next set.",
            "Yes.",
            "Yeah",
            "OK",
            "Okay.",
            "Okay, yes please",
            "Hey Emily, go on",
            "Keep going.",
            "Again!",
            "Um, next",
            "More practice",
        ] {
            assert!(wants_more(text), "{text}");
        }
        assert_eq!(more_kind("Next."), Some(More::Next));
        assert_eq!(more_kind("More"), Some(More::Next));
        assert_eq!(more_kind("Continue"), Some(More::Next));
        assert_eq!(more_kind("Again."), Some(More::Again));
        assert_eq!(more_kind("More practice, please"), Some(More::Again));
        assert_eq!(more_kind("Why?"), None);
        for text in [
            "",
            "No.",
            "Stop.",
            "Why?",
            "I want more words",
            "Emily",
            "Hey",
        ] {
            assert!(!wants_more(text), "{text}");
        }
    }

    #[test]
    fn a_short_statement_at_a_rule_is_an_answer_and_a_question_is_not() {
        for text in [
            "I understand",
            "Okay, got it",
            "Okay got it",
            "Okay.",
            "Yes",
            "",
            "Mm-hmm",
        ] {
            assert!(is_acknowledgement(text), "{text}");
        }
        for text in [
            "Why does it change?",
            "What is the circle called",
            "Wait?",
            "Stop",
            "Wait",
            "Hold on",
            "I don't understand",
            "I do not understand",
            "No",
            "Help",
            "Can you explain that again please",
            "that makes sense and I would like to go on now",
        ] {
            assert!(!is_acknowledgement(text), "{text}");
        }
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
            Heard::Unsure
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

    #[test]
    fn a_learner_who_says_it_was_right_is_a_command_not_an_attempt() {
        let target = item("あ", "a");
        for text in [
            "I said it right.",
            "No, I said it right",
            "I said that correctly.",
            "That was right.",
            "Hey Emily, I said it right please",
            "But I said it right though",
            "I got it right",
        ] {
            assert!(says_it_was_right(text), "{text}");
            assert_eq!(
                classify(text, Some(0.9), 1.5, &target),
                Heard::Command(Command::SaidRight),
                "{text}"
            );
        }
        for text in [
            "Was that right?",
            "I said it right?",
            "Right.",
            "That's right",
            "Why was that wrong when I said it right yesterday and today",
            "Okay",
            "",
        ] {
            assert!(!says_it_was_right(text), "{text}");
        }
    }

    #[test]
    fn a_clear_ask_for_more_is_told_from_a_bare_yes() {
        for (text, kind) in [
            ("More", More::Next),
            ("More words please", More::Next),
            ("Another one please", More::Next),
            ("Another set", More::Next),
            ("Next word", More::Next),
            ("Give me more", More::Next),
            ("One more", More::Next),
            ("Keep going", More::Next),
            ("Again", More::Again),
            ("Another one again", More::Again),
        ] {
            assert_eq!(more_request(text), Some(kind), "{text}");
        }
        for text in [
            "Yes",
            "Okay",
            "Yeah.",
            "I want more words",
            "No more",
            "What's next?",
            "Why?",
            "",
        ] {
            assert_eq!(more_request(text), None, "{text}");
        }
    }

    #[test]
    fn the_voice_check_and_the_reset_are_asked_for_in_a_few_plain_words() {
        for text in [
            "Voice check.",
            "voice check please",
            "Let's do a voice check",
            "Emily, run the voice check",
            "start a voice check",
        ] {
            assert_eq!(voice_request(text), Some(Voice::Check), "{text}");
        }
        for text in [
            "Reset my voice tuning.",
            "reset voice tuning",
            "forget my voice tuning",
            "Please clear my voice tuning",
        ] {
            assert_eq!(voice_request(text), Some(Voice::Reset), "{text}");
        }
        for text in [
            "Stop the voice check",
            "cancel the voice check please",
            "end voice check",
        ] {
            assert_eq!(voice_request(text), Some(Voice::Stop), "{text}");
        }
        for text in [
            "No voice check, thanks",
            "Don't do the voice check",
            "not now, no voice check",
            "don't reset my voice tuning",
            "skip the voice check",
            "voice check later",
            "What is a voice check?",
            "Why do I need a voice check",
            "I checked my voice yesterday and it was fine and then I went home",
            "Okay.",
            "か",
        ] {
            assert_eq!(voice_request(text), None, "{text}");
        }
    }

    #[test]
    fn the_offer_is_accepted_or_declined_in_plain_words() {
        for text in ["Yes.", "yeah", "Sure!", "Yes, please", "go ahead"] {
            assert_eq!(offer_answer(text), Some(Offer::Yes), "{text}");
        }
        for text in ["No thanks.", "Not now", "maybe later", "Nope"] {
            assert_eq!(offer_answer(text), Some(Offer::No), "{text}");
        }
        // "Okay" and "no" are kana to the recogniser; a question or a sentence is the model's.
        for text in [
            "Okay.",
            "No.",
            "Why?",
            "yes I want to know what it keeps",
            "か",
        ] {
            assert_eq!(offer_answer(text), None, "{text}");
        }
    }

    #[test]
    fn an_english_answer_is_an_attempt_unless_it_is_a_command_or_a_question() {
        let mut meaning = item("あめ", "ame");
        meaning.kind = crate::items::Kind::Mean;
        let heard = |text: &str, seconds: f32| classify(text, Some(0.9), seconds, &meaning);
        assert_eq!(heard("rain", 1.0), Heard::Attempt);
        assert_eq!(heard("I think it is the rain.", 2.5), Heard::Attempt);
        assert_eq!(heard("Why is it written like that?", 2.0), Heard::Other);
        assert_eq!(heard("How do you say rain?", 2.0), Heard::Other);
        assert_eq!(heard("again", 1.0), Heard::Command(Command::Again));
        // An answer that looks like a command or a question is still an answer.
        let mut who = item("だれ", "dare");
        who.kind = crate::items::Kind::Mean;
        who.answers = vec!["who".into(), "next".into(), "again".into()];
        for word in ["who", "next", "Again.", "Who is it?"] {
            assert_eq!(
                classify(word, Some(0.9), 1.0, &who),
                Heard::Attempt,
                "{word}"
            );
        }
        assert_eq!(
            classify("I don't know", Some(0.9), 1.0, &who),
            Heard::Command(Command::DontKnow)
        );
        assert_eq!(
            heard("I don't know", 1.5),
            Heard::Command(Command::DontKnow)
        );
        assert_eq!(
            heard("one two three four five six seven eight nine ten", 9.0),
            Heard::Other
        );
    }
}
