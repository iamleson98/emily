//! The card a plugin can show in the overlay: a title, rows of coloured text, a small footer.

use std::fmt;
use std::sync::Arc;

use serde::Serialize;

/// A compact block above the reply text.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Card {
    /// Heading line.
    pub title: String,
    /// Lines of inline segments.
    pub rows: Vec<Vec<Segment>>,
    /// Small dim line at the bottom (a credit such as "VOICEVOX:No.7").
    pub footer: Option<String>,
    /// Big glyphs drawn above the rows (about 56 pt), side by side; empty for a plain card.
    pub hero: Vec<Glyph>,
    /// Draw an arrow between the hero glyphs (か → が) instead of just a gap.
    pub hero_arrow: bool,
    /// Progress dots in the footer, one per item: `Good` right, `Bad` missed, `Dim` not yet.
    pub dots: Vec<Tone>,
}

/// One big character of a card's hero line, with an optional small caption under it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Glyph {
    /// The character (or a short word).
    pub text: String,
    /// Small line under it (its romaji).
    pub caption: Option<String>,
    /// Its colour.
    pub tone: Tone,
}

/// A piece of text in a card row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Segment {
    /// The text.
    pub text: String,
    /// Small reading shown above the text (furigana).
    pub ruby: Option<String>,
    /// Its colour.
    pub tone: Tone,
}

/// The colour role of a [`Segment`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    /// Normal text.
    #[default]
    Normal,
    /// Less important.
    Dim,
    /// Right, well done.
    Good,
    /// Almost right.
    Warn,
    /// Wrong.
    Bad,
    /// Highlighted.
    Accent,
}

/// Shows or clears the overlay card. Cheap to clone; safe to call from any thread.
#[derive(Clone)]
pub struct CardSink(Arc<dyn Fn(Option<Card>) + Send + Sync>);

impl CardSink {
    /// A sink that calls `show` with `Some(card)` to show or replace the card and `None` to
    /// clear it.
    pub fn new(show: impl Fn(Option<Card>) + Send + Sync + 'static) -> Self {
        Self(Arc::new(show))
    }

    /// A sink that drops everything (text mode, tests).
    pub fn none() -> Self {
        Self::new(|_| {})
    }

    /// Show or replace the card (`Some`), or clear it (`None`).
    pub fn show(&self, card: Option<Card>) {
        (self.0)(card);
    }
}

impl fmt::Debug for CardSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CardSink")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_card_has_no_hero_and_no_dots() {
        let card = Card::default();
        assert!(card.hero.is_empty() && card.dots.is_empty() && !card.hero_arrow);
        let hero = Card {
            hero: vec![Glyph {
                text: "か".into(),
                caption: Some("ka".into()),
                tone: Tone::Accent,
            }],
            dots: vec![Tone::Good, Tone::Dim],
            ..Card::default()
        };
        assert_eq!(hero.clone(), hero);
        assert_ne!(hero, card);
    }
}
