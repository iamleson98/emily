//! A drill that runs by itself, without the language model: Emily says an item, listens, grades
//! the attempt with the scorer and moves on. Each set goes through two passes:
//!
//! 1. **Repeat**: Emily says the item and shows it; the learner repeats. Not recorded: copying
//!    a sound is not knowing it.
//! 2. **Recall**: a kana is shown without sound ("read this one"), or a word is asked by its
//!    English meaning. This is what the spaced review records.
//!
//! A miss gets one more try with a precise hint; a second miss moves on. The learner can say
//! "again", "slower", "skip" or "I don't know" at any time.

use emily_plugin::{Card, Segment, Tone};

use crate::score::{Check, ctc};

/// What is being drilled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Single hiragana: recall is reading the shape aloud.
    Kana,
    /// Words and phrases: recall is saying it from the English meaning.
    Word,
}

/// One item of a drill.
#[derive(Debug, Clone, PartialEq)]
pub struct DrillItem {
    /// What is recorded in the progress (the word as written, or the kana).
    pub key: String,
    /// What is spoken and shown (may have kanji).
    pub text: String,
    /// The reading in hiragana: what is scored.
    pub kana: String,
    /// Romaji, for the card.
    pub romaji: String,
    /// The English meaning (words).
    pub meaning: Option<String>,
    /// A picture hint for the shape (kana).
    pub hint: Option<String>,
}

/// The two passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Say it after Emily.
    Repeat,
    /// Read it, or say it from the meaning.
    Recall,
}

/// Something the learner said that is not an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Say it again.
    Again,
    /// Say it slowly, sound by sound.
    Slower,
    /// Skip this item.
    Skip,
    /// "I don't know": show the answer.
    DontKnow,
}

/// What the drill wants said and shown after a turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// Spoken (Japanese inside 「」).
    pub speech: String,
    /// Shown with the speech.
    pub card: Card,
    /// A recall result to save: (key, right).
    pub record: Option<(String, bool)>,
    /// The drill is over; practice goes back to the model.
    pub finished: bool,
}

const PRAISE: [&str; 5] = ["Good.", "Nice.", "Yes, that's it.", "Well done.", "Right."];

/// A running drill.
#[derive(Debug, Clone)]
pub struct Drill {
    kind: Kind,
    items: Vec<DrillItem>,
    pos: usize,
    stage: Stage,
    /// Misses on the current item.
    tries: u32,
    /// The answer was shown in recall: the next attempt is practice, not a test.
    revealed: bool,
    /// Recall results so far.
    right: u32,
    missed: Vec<String>,
    turns: usize,
    footer: Option<String>,
}

impl Drill {
    /// A drill over `items` (at least one). `credit` is the voice credit for the card footer.
    pub fn new(kind: Kind, items: Vec<DrillItem>, credit: Option<String>) -> Option<Self> {
        (!items.is_empty()).then_some(Self {
            kind,
            items,
            pos: 0,
            stage: Stage::Repeat,
            tries: 0,
            revealed: false,
            right: 0,
            missed: Vec::new(),
            turns: 0,
            footer: credit,
        })
    }

    /// The item being practised.
    pub fn current(&self) -> &DrillItem {
        &self.items[self.pos.min(self.items.len() - 1)]
    }

    /// The pass the drill is in.
    pub fn stage(&self) -> Stage {
        self.stage
    }

    /// The first line, for the model to say when the drill starts, and the first card.
    pub fn opening(&self) -> (String, Card) {
        let what = match (self.kind, self.items.len()) {
            (Kind::Kana, n) => format!("{n} kana"),
            (Kind::Word, 1) => "one word".to_owned(),
            (Kind::Word, n) => format!("{n} words"),
        };
        let text = &self.current().text;
        (
            format!("{what} today. Repeat after me: 「{text}」."),
            self.card(None),
        )
    }

    /// One line for the model about where the drill is.
    pub fn note(&self) -> String {
        let stage = match self.stage {
            Stage::Repeat => "repeat after me",
            Stage::Recall => "recall",
        };
        format!(
            "A drill runs by itself and grades attempts by listening: item {} of {} ({}), {stage} pass. \
             You only get turns that are not attempts. Answer briefly, then end with: {}",
            self.pos + 1,
            self.items.len(),
            self.current().text,
            self.prompt()
        )
    }

    /// The prompt for the current item.
    pub fn prompt(&self) -> String {
        let item = self.current();
        match (self.stage, self.kind) {
            (Stage::Repeat, _) => format!("Say 「{}」.", item.text),
            (Stage::Recall, Kind::Kana) => "Read the one on the screen.".to_owned(),
            (Stage::Recall, Kind::Word) => format!(
                "How do you say \"{}\"?",
                item.meaning.as_deref().unwrap_or(&item.romaji)
            ),
        }
    }

    /// Grade an attempt. `check` is `None` when the audio could not be scored.
    pub fn attempt(&mut self, check: Option<&Check>, margin: f64) -> Step {
        self.turns += 1;
        let item = self.current().clone();
        let Some(check) = check.filter(|c| !c.heard.is_empty()) else {
            return self.say(
                format!("I didn't catch that. {}", self.prompt()),
                None,
                None,
            );
        };
        let fault = check.worst(margin);
        let practice = self.stage == Stage::Repeat || self.revealed;
        match fault {
            None => {
                let praise = PRAISE[self.turns % PRAISE.len()];
                let record = (!practice).then(|| (item.key.clone(), true));
                if record.is_some() {
                    self.right += 1;
                }
                let lead = if self.stage == Stage::Recall && !self.revealed {
                    format!("{praise} 「{}」.", item.text)
                } else {
                    praise.to_owned()
                };
                self.advance(lead, record)
            }
            Some((mora, fault)) => {
                self.tries += 1;
                let map = Some(mora_map(&item.kana, mora));
                if self.tries < 2 {
                    let speech = if practice {
                        let said = mora_text(&item.kana, mora);
                        format!(
                            "Close: {}. Again: 「{}」.",
                            fault.describe(&said),
                            item.text
                        )
                    } else {
                        "Not quite. Try once more.".to_owned()
                    };
                    let shown = if practice { map } else { None };
                    return self.say(speech, shown, None);
                }
                if practice {
                    let lead = format!("Let's move on; we'll come back to 「{}」.", item.text);
                    self.advance(lead, None)
                } else {
                    self.missed.push(item.key.clone());
                    let lead = format!("That one is 「{}」.", item.text);
                    self.advance(lead, Some((item.key, false)))
                }
            }
        }
    }

    /// Act on a command.
    pub fn command(&mut self, command: Command) -> Step {
        let item = self.current().clone();
        match command {
            Command::Again => self.say(self.prompt(), None, None),
            Command::Slower => {
                let slow = slow(&item.kana);
                match self.stage {
                    Stage::Recall if !self.revealed => self.say(self.prompt(), None, None),
                    _ => self.say(format!("Slowly: 「{slow}」. Now you."), None, None),
                }
            }
            Command::Skip => {
                self.missed.retain(|k| *k != item.key);
                self.advance("Okay, skipping that one.".to_owned(), None)
            }
            Command::DontKnow => match self.stage {
                Stage::Recall if !self.revealed => {
                    self.revealed = true;
                    self.missed.push(item.key.clone());
                    self.tries = 0;
                    let step = self.say(
                        format!("It's 「{}」. Say it.", item.text),
                        None,
                        Some((item.key, false)),
                    );
                    Step {
                        card: self.reveal_card(),
                        ..step
                    }
                }
                _ => self.say(format!("Just copy me: 「{}」.", item.text), None, None),
            },
        }
    }

    /// Move to the next item (or pass, or the end), leading with `lead`.
    fn advance(&mut self, lead: String, record: Option<(String, bool)>) -> Step {
        self.tries = 0;
        self.revealed = false;
        self.pos += 1;
        if self.pos < self.items.len() {
            let next = match self.stage {
                Stage::Repeat => format!("Next: 「{}」.", self.current().text),
                Stage::Recall => self.prompt(),
            };
            return self.say(format!("{lead} {next}"), None, record);
        }
        if self.stage == Stage::Repeat {
            self.stage = Stage::Recall;
            self.pos = 0;
            let how = match self.kind {
                Kind::Kana => "Now without my help: read each one aloud.",
                Kind::Word => "Now without my help: I say the English, you say the Japanese.",
            };
            let first = self.prompt();
            return self.say(format!("{lead} {how} {first}"), None, record);
        }
        // The end.
        let n = self.items.len();
        let mut end = format!("{lead} That's the set: {} of {n} right.", self.right);
        if !self.missed.is_empty() {
            let missed: Vec<String> = self.missed.iter().map(|k| format!("「{k}」")).collect();
            end.push_str(&format!(" We'll review {} again soon.", missed.join(" ")));
        }
        end.push_str(" More, or stop here?");
        Step {
            speech: end,
            card: self.summary_card(),
            record,
            finished: true,
        }
    }

    fn say(
        &self,
        speech: String,
        map: Option<Vec<Segment>>,
        record: Option<(String, bool)>,
    ) -> Step {
        Step {
            speech,
            card: self.card(map),
            record,
            finished: false,
        }
    }

    /// The card for the current item; `map` is the mora map of a miss.
    fn card(&self, map: Option<Vec<Segment>>) -> Card {
        let item = self.current();
        let recall = self.stage == Stage::Recall && !self.revealed;
        let title = match (recall, self.kind) {
            (false, _) => "Repeat after me",
            (true, Kind::Kana) => "Read this",
            (true, Kind::Word) => "Say it in Japanese",
        };
        let mut rows = Vec::new();
        if recall && self.kind == Kind::Word {
            rows.push(vec![plain(
                item.meaning.as_deref().unwrap_or("?"),
                Tone::Normal,
            )]);
        } else {
            rows.push(vec![Segment {
                text: item.text.clone(),
                ruby: (item.text != item.kana).then(|| item.kana.clone()),
                tone: Tone::Normal,
            }]);
            if !recall {
                rows.push(vec![plain(&item.romaji, Tone::Dim)]);
                if let Some(meaning) = &item.meaning {
                    rows.push(vec![plain(meaning, Tone::Normal)]);
                }
                if let Some(hint) = &item.hint {
                    rows.push(vec![plain(hint, Tone::Dim)]);
                }
            }
        }
        if let Some(map) = map {
            rows.push(map);
        }
        let mut footer = format!("{} of {}", self.pos + 1, self.items.len());
        if let Some(credit) = &self.footer {
            footer.push_str(" · ");
            footer.push_str(credit);
        }
        Card {
            title: title.to_owned(),
            rows,
            footer: Some(footer),
        }
    }

    /// The current item shown in full (after "I don't know").
    fn reveal_card(&self) -> Card {
        self.card(None)
    }

    fn summary_card(&self) -> Card {
        let rows = self
            .items
            .iter()
            .map(|item| {
                let tone = if self.missed.contains(&item.key) {
                    Tone::Bad
                } else {
                    Tone::Good
                };
                vec![
                    plain(&item.text, tone),
                    plain(
                        &format!("  {}", item.meaning.as_deref().unwrap_or(&item.romaji)),
                        Tone::Dim,
                    ),
                ]
            })
            .collect();
        Card {
            title: format!("{} of {} right", self.right, self.items.len()),
            rows,
            footer: self.footer.clone(),
        }
    }
}

fn plain(text: &str, tone: Tone) -> Segment {
    Segment {
        text: text.to_owned(),
        ruby: None,
        tone,
    }
}

/// The kana of mora `index` of `kana`.
fn mora_text(kana: &str, index: usize) -> String {
    let chars = ctc::to_hiragana(kana);
    ctc::moras(&chars)
        .get(index)
        .map(|&(a, b)| chars[a..b].iter().collect())
        .unwrap_or_default()
}

/// The reading with the mora at `bad` in red and the rest in green.
fn mora_map(kana: &str, bad: usize) -> Vec<Segment> {
    let chars = ctc::to_hiragana(kana);
    ctc::moras(&chars)
        .iter()
        .enumerate()
        .map(|(i, &(a, b))| {
            let tone = if i == bad { Tone::Bad } else { Tone::Good };
            plain(&chars[a..b].iter().collect::<String>(), tone)
        })
        .collect()
}

/// The reading split into moras with pauses (こ、ん、に、ち、は).
fn slow(kana: &str) -> String {
    let chars = ctc::to_hiragana(kana);
    let parts: Vec<String> = ctc::moras(&chars)
        .iter()
        .map(|&(a, b)| chars[a..b].iter().collect())
        .collect();
    if parts.is_empty() {
        kana.to_owned()
    } else {
        parts.join("、")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::ctc::tests::speaking;

    fn kana_items() -> Vec<DrillItem> {
        ["あ", "い"]
            .iter()
            .map(|k| DrillItem {
                key: (*k).into(),
                text: (*k).into(),
                kana: (*k).into(),
                romaji: if *k == "あ" { "a".into() } else { "i".into() },
                meaning: None,
                hint: crate::hints::shape(k),
            })
            .collect()
    }

    fn said(spoken: &str, target: &str) -> Check {
        ctc::check(&speaking(spoken), &ctc::to_hiragana(target))
    }

    #[test]
    fn a_kana_set_goes_through_repeat_then_recall_and_records_only_recall() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), Some("VOICEVOX:No.7".into())).unwrap();
        let (opening, card) = drill.opening();
        assert_eq!(opening, "2 kana today. Repeat after me: 「あ」.");
        assert_eq!(card.title, "Repeat after me");
        assert_eq!(card.footer.as_deref(), Some("1 of 2 · VOICEVOX:No.7"));
        assert!(card.rows.iter().flatten().any(|s| s.text.contains("apple")));

        let step = drill.attempt(Some(&said("あ", "あ")), 5.0);
        assert!(step.speech.ends_with("Next: 「い」."), "{}", step.speech);
        assert_eq!(step.record, None);

        let step = drill.attempt(Some(&said("い", "い")), 5.0);
        assert!(
            step.speech.contains("Now without my help"),
            "{}",
            step.speech
        );
        assert!(step.speech.ends_with("Read the one on the screen."));
        assert_eq!(step.card.title, "Read this");
        assert_eq!(step.card.rows.len(), 1, "recall shows only the kana");
        assert_eq!(drill.stage(), Stage::Recall);

        let step = drill.attempt(Some(&said("あ", "あ")), 5.0);
        assert_eq!(step.record, Some(("あ".into(), true)));
        assert!(
            step.speech.contains("「あ」."),
            "the answer is said: {}",
            step.speech
        );

        let step = drill.attempt(Some(&said("え", "い")), 5.0);
        assert_eq!(step.speech, "Not quite. Try once more.");
        assert_eq!(step.record, None);
        let step = drill.attempt(Some(&said("え", "い")), 5.0);
        assert_eq!(step.record, Some(("い".into(), false)));
        assert!(step.finished);
        assert!(
            step.speech.contains("That one is 「い」."),
            "{}",
            step.speech
        );
        assert!(step.speech.contains("1 of 2 right"), "{}", step.speech);
        assert!(step.speech.contains("review 「い」"), "{}", step.speech);
        assert_eq!(step.card.rows[1][0].tone, Tone::Bad);
    }

    #[test]
    fn a_miss_in_repeat_names_the_sound_and_shows_the_mora_map() {
        let items = vec![DrillItem {
            key: "おばあさん".into(),
            text: "おばあさん".into(),
            kana: "おばあさん".into(),
            romaji: "obaasan".into(),
            meaning: Some("grandmother".into()),
            hint: None,
        }];
        let mut drill = Drill::new(Kind::Word, items, None).unwrap();
        let step = drill.attempt(Some(&said("おばさん", "おばあさん")), 5.0);
        assert_eq!(
            step.speech,
            "Close: hold 「あ」 longer, it's a long sound. Again: 「おばあさん」."
        );
        let map = step.card.rows.last().unwrap();
        let tones: Vec<Tone> = map.iter().map(|s| s.tone).collect();
        assert_eq!(
            tones,
            [Tone::Good, Tone::Good, Tone::Bad, Tone::Good, Tone::Good]
        );
        let step = drill.attempt(Some(&said("おばさん", "おばあさん")), 5.0);
        assert!(step.speech.starts_with("Let's move on"), "{}", step.speech);
        assert!(
            step.speech.contains("How do you say \"grandmother\"?"),
            "{}",
            step.speech
        );
        assert_eq!(step.card.title, "Say it in Japanese");
        assert_eq!(step.card.rows[0][0].text, "grandmother");
    }

    #[test]
    fn nothing_heard_asks_again_without_counting() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let step = drill.attempt(Some(&said("", "あ")), 5.0);
        assert_eq!(step.speech, "I didn't catch that. Say 「あ」.");
        let step = drill.attempt(None, 5.0);
        assert_eq!(step.speech, "I didn't catch that. Say 「あ」.");
        assert_eq!(drill.current().key, "あ");
    }

    #[test]
    fn commands_repeat_slow_down_skip_and_reveal() {
        let items = vec![DrillItem {
            key: "こんにちは".into(),
            text: "こんにちは".into(),
            kana: "こんにちわ".into(),
            romaji: "konnichiwa".into(),
            meaning: Some("Hello".into()),
            hint: None,
        }];
        let mut drill = Drill::new(Kind::Word, items, None).unwrap();
        assert_eq!(drill.command(Command::Again).speech, "Say 「こんにちは」.");
        assert_eq!(
            drill.command(Command::Slower).speech,
            "Slowly: 「こ、ん、に、ち、わ」. Now you."
        );
        let step = drill.command(Command::Skip);
        assert!(
            step.speech.contains("How do you say \"Hello\"?"),
            "{}",
            step.speech
        );
        let step = drill.command(Command::DontKnow);
        assert_eq!(step.speech, "It's 「こんにちは」. Say it.");
        assert_eq!(step.record, Some(("こんにちは".into(), false)));
        assert_eq!(step.card.title, "Repeat after me");
        // After the answer was shown, a right attempt is practice: nothing more is recorded.
        let step = drill.attempt(Some(&said("こんにちわ", "こんにちわ")), 5.0);
        assert_eq!(step.record, None);
        assert!(step.finished);
        assert!(step.speech.contains("0 of 1 right"), "{}", step.speech);
    }

    #[test]
    fn the_note_tells_the_model_how_to_hand_back() {
        let drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let note = drill.note();
        assert!(
            note.contains("item 1 of 2 (あ), repeat after me pass"),
            "{note}"
        );
        assert!(note.ends_with("end with: Say 「あ」."), "{note}");
    }
}
