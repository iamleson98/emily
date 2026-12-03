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
    /// The question Emily asks. `{say}` is the reading, `{en}` the meaning.
    pub prompt: &'static str,
    /// The line that starts the recall of a set of this kind.
    pub lead_in: &'static str,
    /// The card's title for the recall.
    pub title: &'static str,
}

impl Kind {
    /// The kinds a card may ask for, in the order the model sees them.
    pub const ALL: [Kind; 3] = [Kind::Read, Kind::Say, Kind::Mean];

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
                prompt: "What does 「{say}」 mean?",
                lead_in: "Now without my help: I say the Japanese, you tell me what it means.",
                title: "What does it mean?",
            },
        }
    }

    /// The kind a card names (`read`, `say`, `mean`).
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
        assert_eq!(Kind::parse("listen"), None);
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
    }

    #[test]
    fn the_table_rows_are_told_apart() {
        let prefixes: Vec<&str> = Kind::ALL.iter().map(|k| k.spec().prefix).collect();
        assert_eq!(prefixes, ["r|", "", "m|"]);
        let english: Vec<Kind> = Kind::ALL
            .into_iter()
            .filter(|k| k.spec().in_english)
            .collect();
        assert_eq!(english, [Kind::Mean]);
        assert!(
            Kind::ALL
                .iter()
                .filter(|k| k.spec().alone)
                .all(|k| k.spec().in_english)
        );
    }
}
