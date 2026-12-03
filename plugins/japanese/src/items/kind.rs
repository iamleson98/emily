//! The kinds of step a drill can ask for, in one table.
//!
//! Everything the engine needs to know about a kind is a field of its [`KindSpec`]: what the card
//! shows, what the learner says and who grades it, how a miss is helped, whether the result goes
//! into the review. A new kind is a new row here, not new code elsewhere.

use serde::{Deserialize, Serialize};

/// What the learner is asked to do with an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Read the written text aloud.
    #[default]
    Read,
    /// Say it in Japanese, from the English meaning.
    Say,
    /// Say what it means, in English, from the Japanese.
    Mean,
    /// Hear it with the card hidden and say what it means, in English.
    Listen,
    /// Fill the blank of a sentence: say the missing word, or the whole sentence.
    Cloze,
}

/// What the card shows while the answer is still hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    /// The text alone, with no reading above it.
    Text,
    /// The English meaning.
    English,
    /// The text with its reading above it.
    TextWithReading,
    /// A sentence with its blank, and its English meaning under it.
    Blank,
    /// Nothing: Emily says it and the learner listens.
    Hidden,
}

/// How a missed recall is helped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ladder {
    /// The answer is shown at once and practised.
    Reveal,
    /// The first miss gets a cue (the first sound or letter); the second shows the answer.
    Cue,
}

/// One row of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindSpec {
    /// The name the model uses in a card's `k`.
    pub name: &'static str,
    /// What its progress key starts with. A word said from its meaning keeps the bare text, which
    /// is how the first versions of the tutor wrote it.
    pub prefix: &'static str,
    /// What the card shows while the answer is hidden.
    pub cue: Cue,
    /// The learner answers in English, graded on the transcript (the others are graded by ear).
    pub in_english: bool,
    /// How a miss is helped.
    pub ladder: Ladder,
    /// Recorded only when the card has no other kind to carry its review.
    pub alone: bool,
    /// The card must give the meaning (`en`).
    pub needs_en: bool,
    /// The pitch of the word is checked.
    pub pitch: bool,
    /// A new item is repeated after Emily before it is asked (a cloze is not: the whole
    /// sentence would give the blank away).
    pub repeats: bool,
    /// Where it comes among the recalls of one group: the easier questions first.
    pub rank: u8,
    /// The question Emily asks. `{say}` is the reading, `{en}` the meaning.
    pub prompt: &'static str,
    /// The line that starts the recall of a set of this kind.
    pub lead_in: &'static str,
    /// The card's title for the recall.
    pub title: &'static str,
}

impl Kind {
    /// The kinds a card may ask for, in the order the model sees them.
    pub const ALL: [Kind; 5] = [Kind::Read, Kind::Say, Kind::Mean, Kind::Listen, Kind::Cloze];

    /// The table row of this kind.
    pub const fn spec(self) -> KindSpec {
        match self {
            Self::Read => KindSpec {
                name: "read",
                prefix: "r|",
                cue: Cue::Text,
                in_english: false,
                ladder: Ladder::Reveal,
                alone: false,
                needs_en: false,
                pitch: false,
                repeats: true,
                rank: 2,
                prompt: "Read the one on the screen.",
                lead_in: "Now without my help: read each one aloud.",
                title: "Read this",
            },
            Self::Say => KindSpec {
                name: "say",
                prefix: "",
                cue: Cue::English,
                in_english: false,
                ladder: Ladder::Cue,
                alone: false,
                needs_en: true,
                pitch: true,
                repeats: true,
                rank: 4,
                prompt: "How do you say \"{en}\"?",
                lead_in: "Now without my help: I say the English, you say the Japanese.",
                title: "Say it in Japanese",
            },
            Self::Mean => KindSpec {
                name: "mean",
                prefix: "m|",
                cue: Cue::TextWithReading,
                in_english: true,
                ladder: Ladder::Cue,
                alone: true,
                needs_en: true,
                pitch: false,
                repeats: true,
                rank: 0,
                prompt: "What does 「{say}」 mean?",
                lead_in: "Now without my help: I say the Japanese, you tell me what it means.",
                title: "What does it mean?",
            },
            Self::Listen => KindSpec {
                name: "listen",
                prefix: "l|",
                cue: Cue::Hidden,
                in_english: true,
                ladder: Ladder::Cue,
                alone: true,
                needs_en: true,
                pitch: false,
                repeats: true,
                rank: 1,
                prompt: "Listen: 「{say}」. What does it mean?",
                lead_in: "Now with the card hidden: listen, then tell me what it means.",
                title: "Listen",
            },
            Self::Cloze => KindSpec {
                name: "cloze",
                prefix: "c|",
                cue: Cue::Blank,
                in_english: false,
                ladder: Ladder::Cue,
                alone: false,
                needs_en: true,
                pitch: false,
                repeats: false,
                rank: 3,
                prompt: "Fill in the blank. It means \"{en}\".",
                lead_in: "Now fill in the blanks: say just the missing word.",
                title: "Fill the blank",
            },
        }
    }

    /// The names of the kinds, for a message to the model: `read, say, mean, listen or cloze`.
    pub fn names() -> String {
        let names: Vec<&str> = Self::ALL.iter().map(|k| k.spec().name).collect();
        match names.split_last() {
            Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
            None => String::new(),
        }
    }

    /// The kind a card names (`read`, `say`, `mean`, `listen`, `cloze`).
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_lowercase();
        Self::ALL.into_iter().find(|kind| kind.spec().name == name)
    }

    /// The question for an item that reads `say` and means `en`.
    pub fn prompt(self, say: &str, en: &str) -> String {
        self.spec().prompt.replace("{say}", say).replace("{en}", en)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_is_found_by_its_table_name() {
        for kind in Kind::ALL {
            assert_eq!(Kind::parse(kind.spec().name), Some(kind));
        }
        assert_eq!(Kind::parse(" Say "), Some(Kind::Say));
        assert_eq!(Kind::parse("echo"), None);
        assert_eq!(Kind::names(), "read, say, mean, listen or cloze");
    }

    #[test]
    fn prompts_fill_in_the_reading_and_the_meaning() {
        assert_eq!(
            Kind::Say.prompt("たべる", "to eat"),
            "How do you say \"to eat\"?"
        );
        assert_eq!(
            Kind::Mean.prompt("たべる", "to eat"),
            "What does 「たべる」 mean?"
        );
        assert_eq!(
            Kind::Read.prompt("たべる", "to eat"),
            "Read the one on the screen."
        );
        assert_eq!(
            Kind::Listen.prompt("たべる", "to eat"),
            "Listen: 「たべる」. What does it mean?"
        );
        assert_eq!(
            Kind::Cloze.prompt("たべる", "I eat an apple"),
            "Fill in the blank. It means \"I eat an apple\"."
        );
    }

    #[test]
    fn the_table_rows_are_told_apart() {
        let prefixes: Vec<&str> = Kind::ALL.iter().map(|k| k.spec().prefix).collect();
        assert_eq!(prefixes, ["r|", "", "m|", "l|", "c|"]);
        let english: Vec<Kind> = Kind::ALL
            .into_iter()
            .filter(|k| k.spec().in_english)
            .collect();
        assert_eq!(english, [Kind::Mean, Kind::Listen]);
        let mut ranks: Vec<u8> = Kind::ALL.iter().map(|k| k.spec().rank).collect();
        ranks.sort_unstable();
        assert_eq!(
            ranks,
            [0, 1, 2, 3, 4],
            "each kind has its own place in a group"
        );
        assert!(
            Kind::ALL
                .iter()
                .filter(|k| k.spec().alone)
                .all(|k| k.spec().in_english)
        );
    }
}
