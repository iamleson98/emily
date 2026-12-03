//! The card for the current step: kana as big glyphs, words as text with a reading, and the
//! summary card at the end.

use emily_plugin::{Card, Glyph, Segment, Tone};

use super::{Drill, DrillItem, Stage};
use crate::items::kind::Cue;
use crate::kana::rows;
use crate::romaji;

pub(crate) fn plain(text: &str, tone: Tone) -> Segment {
    Segment {
        text: text.to_owned(),
        ruby: None,
        tone,
    }
}

impl Drill {
    /// The card for the current item; `map` is the mora map of a miss.
    pub(super) fn card(&self, map: Option<Vec<Segment>>) -> Card {
        let item = self.current();
        if item.is_kana() {
            return self.kana_card();
        }
        if item.is_note() {
            return self.note_card(item);
        }
        if self.stage() == Stage::Contrast {
            return self.pair_card(item);
        }
        let stage = self.stage();
        let recall = self.recalling();
        let spec = item.kind.spec();
        let title = match (recall, stage) {
            (true, _) => spec.title,
            (false, Stage::Meet) => "New kana",
            (false, _) => "Repeat after me",
        };
        let mut rows = Vec::new();
        if recall {
            rows.extend(self.cue_rows(item, spec.cue));
        } else {
            rows.push(self.word_text(item, true));
            rows.push(vec![plain(&item.romaji, Tone::Dim)]);
            if let Some(meaning) = &item.meaning {
                rows.push(vec![plain(meaning, Tone::Normal)]);
            }
            if let Some(hint) = &item.hint {
                rows.push(vec![plain(hint, Tone::Dim)]);
            }
        }
        if let Some(map) = map {
            rows.push(map);
        }
        Card {
            title: title.to_owned(),
            rows,
            footer: Some(self.footer_line()),
            ..Card::default()
        }
    }

    /// The card of two words side by side, the one to say last and in the accent colour.
    fn pair_card(&self, item: &DrillItem) -> Card {
        let word = |word: &DrillItem, tone| Segment {
            text: word.written().to_owned(),
            ruby: (word.written() != word.kana).then(|| word.kana.clone()),
            tone,
        };
        let rows = self
            .partner()
            .map(|other| vec![word(other, Tone::Normal)])
            .into_iter()
            .chain([vec![word(item, Tone::Accent)]])
            .collect();
        Card {
            title: "Compare".to_owned(),
            rows,
            footer: Some(self.footer_line()),
            ..Card::default()
        }
    }

    /// What the card shows of `item` while the answer is hidden (see [`Cue`]).
    fn cue_rows(&self, item: &DrillItem, cue: Cue) -> Vec<Vec<Segment>> {
        let meaning = item.meaning.as_deref().unwrap_or("?");
        match cue {
            Cue::English => vec![vec![plain(meaning, Tone::Normal)]],
            Cue::TextWithReading => vec![self.word_text(item, true)],
            Cue::Text => vec![self.word_text(item, false)],
            Cue::Blank => vec![
                vec![plain(&item.text, Tone::Normal)],
                vec![plain(meaning, Tone::Dim)],
            ],
            Cue::Hidden => vec![vec![plain("Listen to me, then answer.", Tone::Dim)]],
        }
    }

    /// The card of a teaching line about a kanji: the kanji big, the line under it.
    fn note_card(&self, item: &DrillItem) -> Card {
        Card {
            title: "New kanji".to_owned(),
            rows: vec![vec![plain(&self.note_text(item).1, Tone::Normal)]],
            footer: Some(self.footer_line()),
            hero: vec![Self::glyph(&item.text, "", false, Tone::Normal)],
            ..Card::default()
        }
    }

    /// The word as a row of segments. Kana-only text the learner can not read yet has those
    /// kana in the warning tone; with kanji the reading goes above it when `reading` is set.
    pub(super) fn word_text(&self, item: &DrillItem, reading: bool) -> Vec<Segment> {
        let known = self.known.as_ref().filter(|k| !k.is_empty());
        let written = item.written();
        if let Some(known) = known.filter(|_| written == item.kana) {
            return known
                .runs(written)
                .into_iter()
                .map(|(text, unknown)| {
                    plain(&text, if unknown { Tone::Warn } else { Tone::Normal })
                })
                .collect();
        }
        vec![Segment {
            text: written.to_owned(),
            ruby: (reading && written != item.kana).then(|| item.kana.clone()),
            tone: Tone::Normal,
        }]
    }

    /// `K row → G · 3 of 8 · VOICEVOX:No.7`: where the learner is in the set, and the credit.
    pub(super) fn footer_line(&self) -> String {
        let place = format!(
            "{} of {}",
            self.at.min(self.steps.len() - 1) + 1,
            self.steps.len()
        );
        let mut parts = Vec::new();
        if let Some(set) = self.set.as_deref() {
            parts.push(rows::title(set));
        }
        parts.push(place);
        if self.unverified.contains(&self.current().key) {
            parts.push("reading not confirmed".to_owned());
        }
        parts.extend(self.footer.clone());
        parts.join(" · ")
    }

    /// One glyph of a kana card, with its romaji under it when `caption` is set.
    pub(super) fn glyph(text: &str, romaji: &str, caption: bool, tone: Tone) -> Glyph {
        Glyph {
            text: text.to_owned(),
            caption: caption.then(|| romaji.to_owned()),
            tone,
        }
    }

    /// A kana card: the shape big, so the learner sees it before reading anything. A meeting or
    /// a rule shows the plain kana and the marked one side by side (か → が) with their romaji;
    /// a recall shows only the glyph, and the romaji comes back after a miss or a reveal.
    pub(super) fn kana_card(&self) -> Card {
        let item = self.current();
        let stage = self.stage();
        let plain_of = rows::plain_of(&item.text).map(|(c, _)| c.to_string());
        let (title, hero, arrow, mut rows) = match stage {
            Stage::Note => {
                let line = Some(self.note_text(item).1);
                let (hero, arrow) = self.pair_hero(item, plain_of.as_deref());
                (
                    "New rule",
                    hero,
                    arrow,
                    line.map(|l| vec![vec![plain(&l, Tone::Normal)]]),
                )
            }
            Stage::Meet => {
                let (hero, arrow) = self.pair_hero(item, plain_of.as_deref());
                let hint = item.hint.as_ref().map(|h| vec![plain(h, Tone::Normal)]);
                ("New kana", hero, arrow, hint.map(|h| vec![h]))
            }
            Stage::Contrast => {
                let mut hero = Vec::new();
                if let Some(other) = self.partner() {
                    hero.push(Self::glyph(&other.text, &other.romaji, true, Tone::Normal));
                }
                hero.push(Self::glyph(&item.text, &item.romaji, true, Tone::Accent));
                ("Compare", hero, false, None)
            }
            _ => {
                let recall = self.recalling();
                // The romaji comes back when the learner is stuck.
                let help = !recall;
                let hero = vec![Self::glyph(&item.text, &item.romaji, help, Tone::Normal)];
                let hint = (!recall)
                    .then(|| item.hint.as_ref().map(|h| vec![plain(h, Tone::Dim)]))
                    .flatten();
                let title = if recall {
                    "Read this"
                } else {
                    "Repeat after me"
                };
                (title, hero, false, hint.map(|h| vec![h]))
            }
        };
        // The hero already shows the kana: no mora map, so the card keeps its height.
        let rows = rows.take().unwrap_or_default();
        Card {
            title: title.to_owned(),
            rows,
            footer: Some(self.footer_line()),
            hero,
            hero_arrow: arrow,
            dots: self.dots(),
        }
    }

    /// The hero of a meeting: the plain kana and the marked one (か → が), or the kana alone.
    pub(super) fn pair_hero(&self, item: &DrillItem, plain: Option<&str>) -> (Vec<Glyph>, bool) {
        match plain {
            Some(base) => (
                vec![
                    Self::glyph(base, &romaji::to_romaji(base), true, Tone::Normal),
                    Self::glyph(&item.text, &item.romaji, true, Tone::Accent),
                ],
                true,
            ),
            None => (
                vec![Self::glyph(&item.text, &item.romaji, true, Tone::Normal)],
                false,
            ),
        }
    }

    /// One dot per kana of the set: green right, red missed, grey not yet.
    pub(super) fn dots(&self) -> Vec<Tone> {
        self.asked()
            .map(|item| {
                if self.missed.contains(&item.key) {
                    Tone::Bad
                } else if self.right_keys.contains(&item.key) {
                    Tone::Good
                } else {
                    Tone::Dim
                }
            })
            .collect()
    }

    /// The current item shown in full (after "I don't know").
    pub(super) fn reveal_card(&self) -> Card {
        self.card(None)
    }

    pub(super) fn summary_card(&self) -> Card {
        if self.asked().all(DrillItem::is_kana) {
            // One row of kana, coloured by how each went: eight rows would not fit.
            let row = self
                .asked()
                .map(|item| {
                    let tone = if self.missed.contains(&item.key) {
                        Tone::Bad
                    } else {
                        Tone::Good
                    };
                    plain(&format!("{} ", item.text), tone)
                })
                .collect();
            return Card {
                title: format!("{} of {} right", self.right, self.total()),
                rows: vec![row],
                footer: self.footer.clone(),
                dots: self.dots(),
                ..Card::default()
            };
        }
        let rows = self
            .asked()
            .take(SUMMARY_ROWS)
            .map(|item| {
                let tone = if self.missed.contains(&item.key) {
                    Tone::Bad
                } else if self.pitch_missed.contains(&item.key) {
                    Tone::Warn
                } else {
                    Tone::Good
                };
                vec![
                    plain(item.written(), tone),
                    plain(
                        &format!("  {}", item.meaning.as_deref().unwrap_or(&item.romaji)),
                        Tone::Dim,
                    ),
                ]
            })
            .collect();
        let mut rows: Vec<Vec<Segment>> = rows;
        if let Some(more) = self.total().checked_sub(SUMMARY_ROWS).filter(|n| *n > 0) {
            rows.push(vec![plain(&format!("and {more} more"), Tone::Dim)]);
        }
        Card {
            title: format!("{} of {} right", self.right, self.total()),
            rows,
            footer: self.footer.clone(),
            ..Card::default()
        }
    }
}

/// The most word rows a summary card lists (the card is only so tall).
pub(super) const SUMMARY_ROWS: usize = 3;
