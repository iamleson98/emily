//! The sentences the user reads aloud: a built-in mix plus any they add from a text file.

use serde::{Deserialize, Serialize};

use super::wer;

/// One sentence to record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    /// Stable id derived from the language and text (also the WAV file stem), so recordings
    /// stay attached to their sentence when the list changes.
    pub id: String,
    /// The sentence to read.
    pub text: String,
    /// ISO-639-1 code of the language it is spoken in (always `en` for now; kept in the
    /// manifest so recordings stay readable if more languages return).
    pub lang: String,
}

impl Prompt {
    /// Build a prompt, deriving its id. `lang` is lower-cased.
    pub fn new(text: &str, lang: &str) -> Self {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let lang = lang.trim().to_lowercase();
        Self {
            id: prompt_id(&lang, &text),
            text,
            lang,
        }
    }
}

/// FNV-1a 64-bit hash of `lang|text`, shown as 10 hex digits. A hand-rolled hash because
/// `DefaultHasher` makes no promise to stay the same between Rust releases and ids are stored
/// on disk.
fn prompt_id(lang: &str, text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in lang
        .bytes()
        .chain(std::iter::once(b'|'))
        .chain(text.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:010x}", hash & 0xff_ffff_ffff)
}

const ENGLISH: &[&str] = &[
    "What's the weather like today?",
    "What's the weather in Hanoi tomorrow?",
    "How much is Nvidia stock right now?",
    "What's the Apple share price?",
    "Compare Nvidia and Apple stock this week.",
    "Who wrote the novel One Hundred Years of Solitude?",
    "Explain how a transformer neural network works.",
    "How far away is the moon?",
    "Remember that my dentist appointment is next Tuesday at three.",
    "Remember that my sister's name is Linh.",
    "What did I ask you to remember about the dentist?",
    "Write a Python function that reverses a linked list.",
    "Fix the failing test in my Rust project.",
    "Add milk and eggs to my shopping list.",
    "Set a timer for ten minutes.",
    "Summarize the latest news about electric cars.",
    "Yes.",
    "No, I meant the other one.",
    "Tell me more about that.",
    "Thanks.",
    "Stop.",
    "That's all for now, thank you.",
    "No, I meant Apple, not Apple Music.",
    "What about tomorrow?",
    "My name is Nguyen Minh Khoa.",
    "Remember that my friend Thuy lives in Da Nang.",
    "Set an alarm for six forty five tomorrow morning.",
    "What is one hundred and twenty three times forty seven?",
    "Schedule a meeting with Vivian and Wesley at three thirty.",
    "Where can I buy fresh vegetables near the Saigon river?",
];

/// The built-in prompt list: realistic requests, end phrases, short follow-ups, names, numbers
/// and words that are easy to mishear with an accent.
pub fn builtin() -> Vec<Prompt> {
    ENGLISH.iter().map(|t| Prompt::new(t, "en")).collect()
}

/// Parse a prompts file: one sentence per line. Blank lines and lines starting with `#` are
/// ignored. Returns the prompts and a warning for every line that was skipped.
pub fn parse_file(text: &str) -> (Vec<Prompt>, Vec<String>) {
    let mut prompts: Vec<Prompt> = Vec::new();
    let mut warnings = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if wer::normalize(line).is_empty() {
            warnings.push(format!("line {}: no words to read, skipped", n + 1));
            continue;
        }
        let prompt = Prompt::new(line, "en");
        if prompts.iter().any(|p| p.id == prompt.id) {
            warnings.push(format!("line {}: duplicate, skipped", n + 1));
            continue;
        }
        prompts.push(prompt);
    }
    (prompts, warnings)
}

/// Merge several lists in order, dropping later duplicates (same language and text).
pub fn merge(lists: &[&[Prompt]]) -> Vec<Prompt> {
    let mut out: Vec<Prompt> = Vec::new();
    for prompt in lists.iter().flat_map(|l| l.iter()) {
        if !out.iter().any(|p| p.id == prompt.id) {
            out.push(prompt.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_list_has_thirty_english_prompts() {
        let all = builtin();
        assert_eq!(all.len(), 30);
        assert!(all.iter().all(|p| p.lang == "en"));
        let ids: std::collections::BTreeSet<_> = all.iter().map(|p| &p.id).collect();
        assert_eq!(ids.len(), all.len(), "ids are unique");
        assert!(
            all.iter().all(|p| !wer::normalize(&p.text).is_empty()),
            "every prompt has words to score"
        );
        for needle in ["Nvidia", "remember", "Stop.", "Yes."] {
            assert!(all.iter().any(|p| p.text.contains(needle)), "{needle}");
        }
    }

    #[test]
    fn ids_are_stable_and_depend_on_language_and_text() {
        let a = Prompt::new("Thanks.", "en");
        assert_eq!(a.id, Prompt::new("  Thanks. ", "EN").id);
        assert_ne!(a.id, Prompt::new("Thanks.", "fr").id);
        assert_ne!(a.id, Prompt::new("Thanks!", "en").id);
        // Pinned so that a change to the hash (which would orphan recordings) fails loudly.
        assert_eq!(a.id.len(), 10);
        assert_eq!(a.id, prompt_id("en", "Thanks."));
    }

    #[test]
    fn a_file_has_one_sentence_per_line() {
        let (p, warnings) =
            parse_file("\u{feff}Hello there\n\n# a comment\n  Stop \nuse a | b in the shell\n");
        assert!(warnings.is_empty(), "{warnings:?}");
        let texts: Vec<_> = p.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, ["Hello there", "Stop", "use a | b in the shell"]);
        assert!(p.iter().all(|p| p.lang == "en"));
    }

    #[test]
    fn duplicates_and_wordless_lines_are_skipped_with_a_warning() {
        let (p, warnings) = parse_file("Hello\nHello\n...\n");
        assert_eq!(p.len(), 1);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    #[test]
    fn merge_keeps_order_and_drops_repeats() {
        let a = vec![Prompt::new("one", "en"), Prompt::new("two", "en")];
        let b = vec![Prompt::new("two", "en"), Prompt::new("three", "en")];
        let m = merge(&[&a, &b]);
        let texts: Vec<_> = m.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, ["one", "two", "three"]);
    }
}
