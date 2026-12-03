//! The items the learner practises: what the model writes ([`parse`]), how each reading is
//! checked ([`verify`]), and the deck that keeps them ([`deck`]).
//!
//! The model plans the lessons and writes the items; the engine runs them. An item is a text, a
//! reading the engine has checked, what it means, and the kinds of step it is practised with
//! (see [`kind`]). Each kind of an item is one entry of the spaced review, under a key that says
//! which ([`facet_key`]).

pub mod deck;
pub mod kind;
pub mod migrate;
pub mod parse;
pub mod verify;

use serde::{Deserialize, Serialize};

pub use deck::Deck;
pub use kind::Kind;

/// How far a reading can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trust {
    /// The text is all kana, or the voice's dictionary read it the same way.
    Verified,
    /// Nothing could confirm the reading. The item is practised but never recorded.
    #[default]
    Unverified,
}

/// The blank of a cloze is written `＿`.
pub const BLANK: char = '＿';

/// What goes in the blank of a cloze: its text and its reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fill {
    /// The word as written (may have kanji).
    pub text: String,
    /// Its reading in hiragana: one of the sounds that is a right answer.
    pub kana: String,
}

/// An item the model wrote, as the deck keeps it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeckItem {
    /// The text as shown (may have kanji). A cloze is shown with its blank (`＿`).
    pub text: String,
    /// The reading in hiragana: what is taught and scored. For a cloze, that of the whole
    /// sentence with the blank filled.
    pub kana: String,
    /// The word that fills the blank of a cloze.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill: Option<Fill>,
    /// The voice's dictionary reads it another way: that is accepted too, never taught.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    /// The accepted English answers; the first is the one shown.
    pub en: Vec<String>,
    /// A cue or a memory aid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The topic, such as `grammar:は` or `kanji:食`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// How it is practised.
    pub kinds: Vec<Kind>,
    /// Whether the reading was confirmed.
    #[serde(default)]
    pub trust: Trust,
}

impl DeckItem {
    /// The English shown for the item: the first accepted answer.
    pub fn meaning(&self) -> Option<&str> {
        self.en.first().map(String::as_str)
    }

    /// The sentence of a cloze with the blank filled; `None` for any other item.
    pub fn filled(&self) -> Option<String> {
        let fill = self.fill.as_ref()?;
        Some(self.text.replacen(BLANK, &fill.text, 1))
    }

    /// Whether the item is about grammar, a kanji, or neither (a word).
    pub fn topic(&self) -> Topic {
        match self.tag.as_deref() {
            Some(tag) if tag.starts_with("grammar") => Topic::Grammar,
            Some(tag) if tag.starts_with("kanji") => Topic::Kanji,
            _ => Topic::Word,
        }
    }
}

/// What an item is about, for the learner profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    /// A word or phrase.
    Word,
    /// A kanji (an example word that teaches it).
    Kanji,
    /// A grammar point.
    Grammar,
}

/// The prefix a word said from its meaning gets when its text is also a kana of the table
/// (は, め): the bare text there is the kana's own progress key.
const KANA_WORD_PREFIX: &str = "s|";

/// The progress key of `text` practised as `kind`: the kind's prefix and the text. A word said
/// from its meaning keeps the bare text, unless that is a kana of the table.
pub fn facet_key(kind: Kind, text: &str) -> String {
    let prefix = match kind {
        Kind::Say if crate::kana::table().is_kana(text) => KANA_WORD_PREFIX,
        kind => kind.spec().prefix,
    };
    format!("{prefix}{text}")
}

/// The text and kind a progress key stands for (the inverse of [`facet_key`], for keys that are
/// not kana of the table).
pub fn parse_key(key: &str) -> (Kind, &str) {
    let prefixed = key.split_once('|').and_then(|(tag, text)| {
        let prefix = format!("{tag}|");
        let kind = Kind::ALL.into_iter().find(|k| k.spec().prefix == prefix);
        kind.or((prefix == KANA_WORD_PREFIX).then_some(Kind::Say))
            .map(|kind| (kind, text))
    });
    prefixed.unwrap_or((Kind::Say, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_say_which_kind_they_are_and_round_trip() {
        assert_eq!(facet_key(Kind::Say, "食べる"), "食べる");
        assert_eq!(facet_key(Kind::Read, "食べる"), "r|食べる");
        assert_eq!(facet_key(Kind::Mean, "食べる"), "m|食べる");
        // A word that is also a kana of the table does not take the kana's own key.
        assert_eq!(facet_key(Kind::Say, "は"), "s|は");
        assert_eq!(facet_key(Kind::Read, "は"), "r|は");
        assert_eq!(parse_key("s|は"), (Kind::Say, "は"));
        for kind in [Kind::Say, Kind::Read, Kind::Mean] {
            assert_eq!(parse_key(&facet_key(kind, "食べる")), (kind, "食べる"));
        }
    }
}
