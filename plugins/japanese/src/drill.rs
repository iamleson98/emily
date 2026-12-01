//! A drill that runs by itself, without the language model: Emily says an item, listens, grades
//! the attempt with the scorer and moves on. A drill is a queue of steps, each one item at one
//! stage:
//!
//! - **Meet**: the first meeting of a new kana. Emily says it and shows the shape hint; the
//!   learner repeats. Not recorded.
//! - **Repeat**: Emily says a word and shows it; the learner repeats. Not recorded: copying a
//!   sound is not knowing it.
//! - **Recall**: a kana is shown without sound ("read this one"), or a word is asked by its
//!   English meaning. This is what the spaced review records.
//!
//! A word drill repeats every word, then recalls every word. A kana drill recalls the kana
//! already learned first (no repeat), then meets the new ones in groups of at most
//! [`GROUP`], recalling each group in reverse order of meeting.
//!
//! A miss gets one more try with a precise hint; a second miss moves on. The learner can say
//! "again", "slower", "skip" or "I don't know" at any time.

use emily_plugin::{Card, Segment, Tone};

use crate::score::{Check, Fault, Limits, Verdict, ctc};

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
    /// The expected pitch of each mora (`true` = high), when it is a single accent phrase worth
    /// checking (words only; `None` = pitch is not checked).
    pub tones: Option<Vec<bool>>,
    /// A kana never practised before the drill started: it is met first, not just recalled.
    pub fresh: bool,
}

/// How many new kana are met before they are recalled.
const GROUP: usize = 3;

/// What a step asks of the learner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Meet a new kana: see its shape hint, say it after Emily.
    Meet,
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
    /// The key of a word whose sounds were right in recall but whose pitch was not.
    pub pitch_miss: Option<String>,
    /// The drill is over; practice goes back to the model.
    pub finished: bool,
}

const PRAISE: [&str; 5] = ["Good.", "Nice.", "Yes, that's it.", "Well done.", "Right."];

/// A running drill.
#[derive(Debug, Clone)]
pub struct Drill {
    kind: Kind,
    items: Vec<DrillItem>,
    /// The queue: (index into `items`, stage).
    steps: Vec<(usize, Stage)>,
    /// The step being done (`steps.len()` once the drill is over).
    at: usize,
    /// Misses on the current item.
    tries: u32,
    /// The answer was shown in recall: the next attempt is practice, not a test.
    revealed: bool,
    /// Recall results so far.
    right: u32,
    missed: Vec<String>,
    /// Words said right in recall with the wrong pitch.
    pitch_missed: Vec<String>,
    turns: usize,
    footer: Option<String>,
}

impl Drill {
    /// A drill over `items` (at least one). `credit` is the voice credit for the card footer.
    pub fn new(kind: Kind, items: Vec<DrillItem>, credit: Option<String>) -> Option<Self> {
        let steps = plan(kind, &items);
        (!items.is_empty()).then_some(Self {
            kind,
            items,
            steps,
            at: 0,
            tries: 0,
            revealed: false,
            right: 0,
            missed: Vec::new(),
            pitch_missed: Vec::new(),
            turns: 0,
            footer: credit,
        })
    }

    /// The item being practised.
    pub fn current(&self) -> &DrillItem {
        &self.items[self.step().0]
    }

    /// The stage of the current step.
    pub fn stage(&self) -> Stage {
        self.step().1
    }

    /// The current step (the last one, once the drill is over).
    fn step(&self) -> (usize, Stage) {
        self.steps[self.at.min(self.steps.len() - 1)]
    }

    /// The first line, for the model to say when the drill starts, and the first card.
    pub fn opening(&self) -> (String, Card) {
        let what = match self.kind {
            Kind::Kana => {
                let fresh = self.items.iter().filter(|i| i.fresh).count();
                let review = self.items.len() - fresh;
                match (review, fresh) {
                    (0, n) => format!("{n} new kana today."),
                    (n, 0) => format!("{n} to review today."),
                    (r, n) => format!("{r} to review and {n} new kana today."),
                }
            }
            Kind::Word => match self.items.len() {
                1 => "one word today.".to_owned(),
                n => format!("{n} words today."),
            },
        };
        let first = match (self.kind, self.stage()) {
            (Kind::Word, Stage::Repeat) => format!("Repeat after me: 「{}」.", self.current().text),
            _ => self.prompt(),
        };
        (format!("{what} {first}"), self.card(None))
    }

    /// One line for the model about where the drill is.
    pub fn note(&self) -> String {
        let stage = match self.stage() {
            Stage::Meet => "meet a new kana",
            Stage::Repeat => "repeat after me",
            Stage::Recall => "recall",
        };
        let item = self.current();
        let shape = item.hint.as_ref().map_or(String::new(), |hint| {
            format!(
                " Shape hint for 「{}」: \"{hint}\". If asked about its shape, use this hint, don't invent one.",
                item.text
            )
        });
        format!(
            "A drill runs by itself and grades attempts by listening: step {} of {} ({}), {stage}. \
             You only get turns that are not attempts.{shape} Answer briefly, then end with: {}",
            self.at.min(self.steps.len() - 1) + 1,
            self.steps.len(),
            item.text,
            self.prompt()
        )
    }

    /// The prompt for the current item.
    pub fn prompt(&self) -> String {
        let item = self.current();
        match (self.stage(), self.kind) {
            (Stage::Meet, _) => meet_speech("New one", item),
            (Stage::Repeat, _) => format!("Say 「{}」.", item.text),
            (Stage::Recall, Kind::Kana) => "Read the one on the screen.".to_owned(),
            (Stage::Recall, Kind::Word) => format!(
                "How do you say \"{}\"?",
                item.meaning.as_deref().unwrap_or(&item.romaji)
            ),
        }
    }

    /// Grade an attempt. `check` is `None` when the audio could not be scored. A sound
    /// fault comes first, then a length fault, then pitch (which only counts in practice;
    /// in recall the sounds were right, so it is recorded as right and kept for the summary).
    pub fn attempt(&mut self, check: Option<&Check>, limits: &Limits) -> Step {
        self.turns += 1;
        let item = self.current().clone();
        let Some(check) = check.filter(|c| !c.heard.is_empty()) else {
            let ask = match self.stage() {
                Stage::Meet => format!("Say 「{}」.", item.text),
                _ => self.prompt(),
            };
            return self.say(format!("I didn't catch that. {ask}"), None, None);
        };
        let practice = self.stage() != Stage::Recall || self.revealed;
        match check.verdict(limits) {
            Verdict::Fine => self.pass(&item, practice),
            Verdict::Pitch(_) if !practice => {
                self.pitch_missed.push(item.key.clone());
                let mut step = self.pass(&item, practice);
                step.pitch_miss = Some(item.key);
                step
            }
            Verdict::Pitch(fault) => {
                let said = format!("Sounds right. Pitch: {}", pitch_hint(&item));
                let hint = format!("{said} Again: 「{}」.", item.text);
                let map = mora_map(&item.kana, &[fault.from, fault.to], Tone::Warn);
                self.miss(&item, practice, hint, map)
            }
            Verdict::Sound(mora, fault) | Verdict::Length(mora, fault) => {
                let hint = sound_hint(&item, mora, fault);
                let map = mora_map(&item.kana, &[mora], Tone::Bad);
                self.miss(&item, practice, hint, map)
            }
        }
    }

    /// The attempt was right: praise it, record it in recall, move on.
    fn pass(&mut self, item: &DrillItem, practice: bool) -> Step {
        let praise = PRAISE[self.turns % PRAISE.len()];
        let record = (!practice).then(|| (item.key.clone(), true));
        if record.is_some() {
            self.right += 1;
        }
        let lead = if self.stage() == Stage::Recall && !self.revealed {
            format!("{praise} 「{}」.", item.text)
        } else {
            praise.to_owned()
        };
        self.advance(lead, record)
    }

    /// A miss: one more try with `hint` (and the mora `map`) in practice, then move on.
    fn miss(&mut self, item: &DrillItem, practice: bool, hint: String, map: Vec<Segment>) -> Step {
        self.tries += 1;
        if self.tries < 2 {
            return if practice {
                self.say(hint, Some(map), None)
            } else {
                self.say("Not quite. Try once more.".to_owned(), None, None)
            };
        }
        if practice {
            let lead = format!("Let's move on; we'll come back to 「{}」.", item.text);
            self.advance(lead, None)
        } else {
            self.missed.push(item.key.clone());
            let lead = format!("That one is 「{}」.", item.text);
            self.advance(lead, Some((item.key.clone(), false)))
        }
    }

    /// Act on a command.
    pub fn command(&mut self, command: Command) -> Step {
        let item = self.current().clone();
        match command {
            Command::Again => self.say(self.prompt(), None, None),
            Command::Slower => {
                let slow = slow(&item.kana);
                match self.stage() {
                    Stage::Recall if !self.revealed => self.say(self.prompt(), None, None),
                    _ => self.say(format!("Slowly: 「{slow}」. Now you."), None, None),
                }
            }
            Command::Skip => {
                self.missed.retain(|k| *k != item.key);
                self.advance("Okay, skipping that one.".to_owned(), None)
            }
            Command::DontKnow => match self.stage() {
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

    /// Move to the next step (or the end), leading with `lead`.
    fn advance(&mut self, lead: String, record: Option<(String, bool)>) -> Step {
        self.tries = 0;
        self.revealed = false;
        let prev = self.stage();
        self.at += 1;
        if self.at < self.steps.len() {
            let next = self.transition(prev);
            return self.say(format!("{lead} {next}"), None, record);
        }
        // The end.
        let n = self.items.len();
        let mut end = format!("{lead} That's the set: {} of {n} right.", self.right);
        if !self.missed.is_empty() {
            let missed: Vec<String> = self.missed.iter().map(|k| format!("「{k}」")).collect();
            end.push_str(&format!(" We'll review {} again soon.", missed.join(" ")));
        }
        if !self.pitch_missed.is_empty() {
            let words: Vec<String> = self
                .pitch_missed
                .iter()
                .map(|k| format!("「{k}」"))
                .collect();
            end.push_str(&format!(" Pitch to practise: {}.", words.join(" ")));
        }
        end.push_str(" More, or stop here?");
        Step {
            speech: end,
            card: self.summary_card(),
            record,
            pitch_miss: None,
            finished: true,
        }
    }

    /// What to say to start the current step, coming from a step at stage `prev`.
    fn transition(&self, prev: Stage) -> String {
        match self.stage() {
            Stage::Meet => {
                let first = !self.steps[..self.at].iter().any(|s| s.1 == Stage::Meet);
                if first {
                    format!(
                        "Now some new ones. {}",
                        meet_speech("New one", self.current())
                    )
                } else {
                    meet_speech("Next new one", self.current())
                }
            }
            Stage::Repeat => format!("Next: 「{}」.", self.current().text),
            Stage::Recall if prev == Stage::Recall => self.prompt(),
            Stage::Recall => {
                let how = match self.kind {
                    Kind::Kana => "Now without my help: read each one aloud.",
                    Kind::Word => "Now without my help: I say the English, you say the Japanese.",
                };
                format!("{how} {}", self.prompt())
            }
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
            pitch_miss: None,
            finished: false,
        }
    }

    /// The card for the current item; `map` is the mora map of a miss.
    fn card(&self, map: Option<Vec<Segment>>) -> Card {
        let item = self.current();
        let stage = self.stage();
        let recall = stage == Stage::Recall && !self.revealed;
        let title = match (recall, self.kind) {
            (false, _) if stage == Stage::Meet => "New kana",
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
                    // A new kana's hint is the point of the card: not dimmed.
                    let tone = if stage == Stage::Meet {
                        Tone::Normal
                    } else {
                        Tone::Dim
                    };
                    rows.push(vec![plain(hint, tone)]);
                }
            }
        }
        if let Some(map) = map {
            rows.push(map);
        }
        let mut footer = format!(
            "{} of {}",
            self.at.min(self.steps.len() - 1) + 1,
            self.steps.len()
        );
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
                } else if self.pitch_missed.contains(&item.key) {
                    Tone::Warn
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

/// The order of the steps. Words: repeat all, then recall all. Kana: recall the ones already
/// learned, then meet the new ones in groups, recalling each group in reverse.
fn plan(kind: Kind, items: &[DrillItem]) -> Vec<(usize, Stage)> {
    let all = 0..items.len();
    if kind == Kind::Word {
        let repeat = all.clone().map(|i| (i, Stage::Repeat));
        return repeat.chain(all.map(|i| (i, Stage::Recall))).collect();
    }
    let (new, review): (Vec<usize>, Vec<usize>) = all.partition(|&i| items[i].fresh);
    let mut steps: Vec<(usize, Stage)> = review.into_iter().map(|i| (i, Stage::Recall)).collect();
    for group in new.chunks(GROUP) {
        steps.extend(group.iter().map(|&i| (i, Stage::Meet)));
        steps.extend(group.iter().rev().map(|&i| (i, Stage::Recall)));
    }
    steps
}

/// `New one: 「た」. Looks like the letters t and a. Say 「た」.` (`intro` starts it).
fn meet_speech(intro: &str, item: &DrillItem) -> String {
    let mut speech = format!("{intro}: 「{}」.", item.text);
    if let Some(hint) = &item.hint {
        let hint = hint.trim().trim_end_matches('.');
        let mut chars = hint.chars();
        if let Some(first) = chars.next() {
            let hint: String = first.to_uppercase().chain(chars).collect();
            speech.push_str(&format!(" {}.", quote_kana(&hint)));
        }
    }
    speech.push_str(&format!(" Say 「{}」.", item.text));
    speech
}

/// `text` with each run of kana put in 「」, so it is spoken by the Japanese voice ("like き with
/// one line fewer").
fn quote_kana(text: &str) -> String {
    let is_kana = |c: char| ('\u{3040}'..='\u{30FF}').contains(&c);
    let mut out = String::new();
    let mut open = false;
    for c in text.chars() {
        if is_kana(c) != open {
            out.push(if open { '」' } else { '「' });
            open = !open;
        }
        out.push(c);
    }
    if open {
        out.push('」');
    }
    out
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

/// What to tell the learner about a wrong sound or length on mora `mora`.
fn sound_hint(item: &DrillItem, mora: usize, fault: &Fault) -> String {
    let said = mora_text(&item.kana, mora);
    format!(
        "Close: {}. Again: 「{}」.",
        fault.describe(&said),
        item.text
    )
}

/// How the word's pitch goes, in a few words: `「はし」 goes high, then low`.
fn pitch_hint(item: &DrillItem) -> String {
    let word = format!("「{}」", item.text);
    let Some(tones) = &item.tones else {
        return format!("{word}.");
    };
    if tones.first() == Some(&true) {
        return format!("{word} goes high, then low.");
    }
    match tones.iter().rposition(|&high| high) {
        Some(last) if last + 1 < tones.len() => format!(
            "{word} rises, then drops after 「{}」.",
            mora_text(&item.kana, last)
        ),
        _ => format!("{word} starts low and rises."),
    }
}

/// The reading with the moras in `marks` in the `mark` tone and the rest in green.
fn mora_map(kana: &str, marks: &[usize], mark: Tone) -> Vec<Segment> {
    let chars = ctc::to_hiragana(kana);
    ctc::moras(&chars)
        .iter()
        .enumerate()
        .map(|(i, &(a, b))| {
            let tone = if marks.contains(&i) { mark } else { Tone::Good };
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

    #[test]
    fn kana_in_a_spoken_hint_is_quoted() {
        assert_eq!(
            quote_kana("Like き with one line fewer"),
            "Like 「き」 with one line fewer"
        );
        assert_eq!(quote_kana("Like ね and わ"), "Like 「ね」 and 「わ」");
        assert_eq!(quote_kana("Two eels"), "Two eels");
    }
    use crate::config::Strictness;
    use crate::score::ctc::tests::speaking;

    fn normal() -> Limits {
        Strictness::Normal.limits()
    }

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
                fresh: true,
                tones: None,
            })
            .collect()
    }

    fn said(spoken: &str, target: &str) -> Check {
        ctc::check(&speaking(spoken), &ctc::to_hiragana(target))
    }

    #[test]
    fn a_new_kana_set_is_met_then_recalled_in_reverse_and_records_only_recall() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), Some("VOICEVOX:No.7".into())).unwrap();
        let (opening, card) = drill.opening();
        let hint = crate::hints::shape("あ").unwrap();
        assert!(
            opening.starts_with("2 new kana today. New one: 「あ」. A "),
            "{opening}"
        );
        assert!(opening.ends_with("Say 「あ」."), "{opening}");
        assert_eq!(card.title, "New kana");
        assert_eq!(card.footer.as_deref(), Some("1 of 4 · VOICEVOX:No.7"));
        assert!(card.rows.iter().flatten().any(|s| s.text == hint));

        let step = drill.attempt(Some(&said("あ", "あ")), &normal());
        assert!(
            step.speech.contains("Next new one: 「い」."),
            "{}",
            step.speech
        );
        assert_eq!(step.record, None);

        let step = drill.attempt(Some(&said("い", "い")), &normal());
        assert!(
            step.speech.contains("Now without my help"),
            "{}",
            step.speech
        );
        assert!(step.speech.ends_with("Read the one on the screen."));
        assert_eq!(step.card.title, "Read this");
        assert_eq!(step.card.rows.len(), 1, "recall shows only the kana");
        assert_eq!(step.card.rows[0][0].text, "い", "recall runs in reverse");
        assert_eq!(drill.stage(), Stage::Recall);

        let step = drill.attempt(Some(&said("い", "い")), &normal());
        assert_eq!(step.record, Some(("い".into(), true)));
        assert!(
            step.speech.contains("「い」."),
            "the answer is said: {}",
            step.speech
        );

        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(step.speech, "Not quite. Try once more.");
        assert_eq!(step.record, None);
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(step.record, Some(("あ".into(), false)));
        assert!(step.finished);
        assert!(
            step.speech.contains("That one is 「あ」."),
            "{}",
            step.speech
        );
        assert!(step.speech.contains("1 of 2 right"), "{}", step.speech);
        assert!(step.speech.contains("review 「あ」"), "{}", step.speech);
        assert_eq!(step.card.rows[0][0].tone, Tone::Bad);
    }

    /// Kana items: the first `reviews` are already learned, the next `new` are fresh.
    fn mixed(reviews: usize, new: usize) -> Vec<DrillItem> {
        let chars = [
            ("あ", "a"),
            ("い", "i"),
            ("う", "u"),
            ("え", "e"),
            ("お", "o"),
            ("か", "ka"),
            ("き", "ki"),
            ("く", "ku"),
            ("け", "ke"),
        ];
        chars[..reviews + new]
            .iter()
            .enumerate()
            .map(|(n, (k, r))| DrillItem {
                key: (*k).into(),
                text: (*k).into(),
                kana: (*k).into(),
                romaji: (*r).into(),
                meaning: None,
                hint: crate::hints::shape(k),
                tones: None,
                fresh: n >= reviews,
            })
            .collect()
    }

    /// The queue as (item, stage letter) pairs, e.g. `["あR", "いM"]`.
    fn queue(drill: &Drill) -> Vec<String> {
        drill
            .steps
            .iter()
            .map(|&(i, stage)| {
                let letter = match stage {
                    Stage::Meet => "M",
                    Stage::Repeat => "P",
                    Stage::Recall => "R",
                };
                format!("{}{letter}", drill.items[i].text)
            })
            .collect()
    }

    #[test]
    fn reviews_come_first_then_new_kana_in_groups_of_three_recalled_in_reverse() {
        // Two reviews (あい) and seven new kana (うえおかきくけ): groups of 3, 3 and 1.
        let drill = Drill::new(Kind::Kana, mixed(2, 7), None).unwrap();
        assert_eq!(
            queue(&drill),
            [
                "あR", "いR", "うM", "えM", "おM", "おR", "えR", "うR", "かM", "きM", "くM", "くR",
                "きR", "かR", "けM", "けR"
            ]
        );
        // Meet steps never come before a review, and every kana is recalled once.
        assert_eq!(
            drill.steps.iter().filter(|s| s.1 == Stage::Recall).count(),
            9
        );
    }

    #[test]
    fn reviews_then_meets_are_announced_naturally() {
        let mut drill = Drill::new(Kind::Kana, mixed(2, 4), None).unwrap();
        let (opening, card) = drill.opening();
        assert_eq!(
            opening,
            "2 to review and 4 new kana today. Read the one on the screen."
        );
        assert_eq!(card.title, "Read this");
        drill.attempt(Some(&said("あ", "あ")), &normal());
        let step = drill.attempt(Some(&said("い", "い")), &normal());
        assert!(
            step.speech.contains("Now some new ones. New one: 「う」."),
            "{}",
            step.speech
        );
        assert_eq!(step.card.title, "New kana");
        for (spoken, next) in [("う", "え"), ("え", "お")] {
            let step = drill.attempt(Some(&said(spoken, spoken)), &normal());
            assert!(
                step.speech.contains(&format!("Next new one: 「{next}」.")),
                "{}",
                step.speech
            );
        }
        // The third meet, then the group's recall (お, え, う), then group two begins.
        for spoken in ["お", "お", "え", "う"] {
            drill.attempt(Some(&said(spoken, spoken)), &normal());
        }
        assert_eq!(drill.stage(), Stage::Meet);
        assert_eq!(drill.current().text, "か");
    }

    #[test]
    fn a_drill_of_only_reviews_never_meets_or_repeats() {
        let mut drill = Drill::new(Kind::Kana, mixed(3, 0), None).unwrap();
        assert_eq!(queue(&drill), ["あR", "いR", "うR"]);
        let (opening, card) = drill.opening();
        assert_eq!(opening, "3 to review today. Read the one on the screen.");
        assert_eq!(card.title, "Read this");
        for spoken in ["あ", "い"] {
            let step = drill.attempt(Some(&said(spoken, spoken)), &normal());
            assert_eq!(step.card.title, "Read this");
            assert!(step.record.is_some());
        }
        let step = drill.attempt(Some(&said("う", "う")), &normal());
        assert!(step.finished);
        assert!(step.speech.contains("3 of 3 right"), "{}", step.speech);
    }

    #[test]
    fn the_meet_card_and_speech_show_the_hint_in_a_normal_tone() {
        let drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let hint = crate::hints::shape("あ").unwrap();
        let card = drill.card(None);
        assert_eq!(card.title, "New kana");
        assert_eq!(card.rows[0][0].text, "あ");
        assert_eq!(card.rows[1][0].text, "a");
        assert_eq!(card.rows[2][0].text, hint);
        assert_eq!(card.rows[2][0].tone, Tone::Normal);
        let mut shown = hint.clone();
        shown.replace_range(..1, &hint[..1].to_uppercase());
        assert_eq!(
            drill.prompt(),
            format!("New one: 「あ」. {shown}. Say 「あ」.")
        );
        // With no hint the speech is just the two parts.
        let mut item = kana_items().remove(0);
        item.hint = None;
        assert_eq!(
            meet_speech("New one", &item),
            "New one: 「あ」. Say 「あ」."
        );
        // A hint that already ends with a full stop does not get two.
        item.hint = Some("looks like the letters t and a.".into());
        assert_eq!(
            meet_speech("Next new one", &item),
            "Next new one: 「あ」. Looks like the letters t and a. Say 「あ」."
        );
    }

    #[test]
    fn meet_commands_behave_like_repeat() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        assert_eq!(drill.command(Command::Again).speech, drill.prompt());
        assert_eq!(
            drill.command(Command::Slower).speech,
            "Slowly: 「あ」. Now you."
        );
        let step = drill.command(Command::DontKnow);
        assert_eq!(step.speech, "Just copy me: 「あ」.");
        assert_eq!(step.record, None);
        let step = drill.command(Command::Skip);
        assert!(
            step.speech.contains("Next new one: 「い」."),
            "{}",
            step.speech
        );
        assert_eq!(drill.stage(), Stage::Meet);
    }

    #[test]
    fn a_miss_in_meet_gets_the_hint_then_moves_on_without_a_record() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert!(step.speech.starts_with("Close:"), "{}", step.speech);
        assert_eq!(step.record, None);
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert!(step.speech.starts_with("Let's move on"), "{}", step.speech);
        assert_eq!(step.record, None);
        assert_eq!(drill.current().text, "い");
    }

    #[test]
    fn only_recall_results_are_recorded_and_counted() {
        let mut drill = Drill::new(Kind::Kana, mixed(1, 2), None).unwrap();
        let mut records = Vec::new();
        let mut last = None;
        // Queue: あR, いM, うM, うR, いR
        for spoken in ["あ", "い", "う", "う", "い"] {
            let step = drill.attempt(Some(&said(spoken, spoken)), &normal());
            records.push(step.record.clone());
            last = Some(step);
        }
        assert_eq!(
            records,
            [
                Some(("あ".into(), true)),
                None,
                None,
                Some(("う".into(), true)),
                Some(("い".into(), true)),
            ]
        );
        let last = last.unwrap();
        assert!(last.finished);
        assert!(last.speech.contains("3 of 3 right"), "{}", last.speech);
        assert_eq!(last.card.title, "3 of 3 right");
    }

    #[test]
    fn a_meet_miss_is_not_in_the_summary_missed_list() {
        let mut drill = Drill::new(Kind::Kana, mixed(0, 1), None).unwrap();
        drill.attempt(Some(&said("え", "あ")), &normal());
        drill.attempt(Some(&said("え", "あ")), &normal());
        let step = drill.attempt(Some(&said("あ", "あ")), &normal());
        assert!(step.finished);
        assert!(step.speech.contains("1 of 1 right"), "{}", step.speech);
        assert!(!step.speech.contains("review"), "{}", step.speech);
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
            fresh: false,
            tones: None,
        }];
        let mut drill = Drill::new(Kind::Word, items, None).unwrap();
        let step = drill.attempt(Some(&said("おばさん", "おばあさん")), &normal());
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
        let step = drill.attempt(Some(&said("おばさん", "おばあさん")), &normal());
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
        let step = drill.attempt(Some(&said("", "あ")), &normal());
        assert_eq!(step.speech, "I didn't catch that. Say 「あ」.");
        let step = drill.attempt(None, &normal());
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
            fresh: false,
            tones: None,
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
        let step = drill.attempt(Some(&said("こんにちわ", "こんにちわ")), &normal());
        assert_eq!(step.record, None);
        assert!(step.finished);
        assert!(step.speech.contains("0 of 1 right"), "{}", step.speech);
    }

    #[test]
    fn the_note_tells_the_model_how_to_hand_back() {
        let drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let note = drill.note();
        assert!(
            note.contains("step 1 of 4 (あ), meet a new kana."),
            "{note}"
        );
        assert!(note.contains("end with: New one: 「あ」."), "{note}");
        assert!(note.ends_with("Say 「あ」."), "{note}");
        let hint = crate::hints::shape("あ").unwrap();
        assert!(
            note.contains(&format!("Shape hint for 「あ」: \"{hint}\"")),
            "{note}"
        );
        // Recall and word stages are named too.
        let review = Drill::new(Kind::Kana, mixed(1, 0), None).unwrap();
        assert!(
            review.note().contains("step 1 of 1 (あ), recall."),
            "{}",
            review.note()
        );
        let words = Drill::new(Kind::Word, hashi(), None).unwrap();
        assert!(!words.note().contains("Shape hint"));
    }

    #[test]
    fn dont_know_in_recall_shows_romaji_and_the_shape_hint() {
        let mut drill = Drill::new(Kind::Kana, mixed(2, 0), None).unwrap();
        let step = drill.command(Command::DontKnow);
        let texts: Vec<&str> = step
            .card
            .rows
            .iter()
            .flatten()
            .map(|s| s.text.as_str())
            .collect();
        let hint = crate::hints::shape("あ").unwrap();
        assert!(texts.contains(&"a"), "{texts:?}");
        assert!(texts.contains(&hint.as_str()), "{texts:?}");
    }

    fn hashi() -> Vec<DrillItem> {
        vec![DrillItem {
            key: "はし".into(),
            text: "はし".into(),
            kana: "はし".into(),
            romaji: "hashi".into(),
            meaning: Some("chopsticks".into()),
            hint: None,
            fresh: false,
            tones: Some(vec![true, false]),
        }]
    }

    /// An attempt at はし with the sounds right and the pitch step as given.
    fn with_pitch(step: f32) -> Check {
        let mut check = said("はし", "はし");
        check.pitch = Some(crate::score::pitch::Pitch {
            tones: vec![true, false],
            steps: vec![Some(step)],
        });
        check
    }

    #[test]
    fn a_pitch_only_miss_in_repeat_says_the_sounds_were_right_and_marks_the_step() {
        let mut drill = Drill::new(Kind::Word, hashi(), None).unwrap();
        // The pitch rose where it should drop.
        let step = drill.attempt(Some(&with_pitch(2.5)), &normal());
        assert_eq!(
            step.speech,
            "Sounds right. Pitch: 「はし」 goes high, then low. Again: 「はし」."
        );
        let tones: Vec<Tone> = step
            .card
            .rows
            .last()
            .unwrap()
            .iter()
            .map(|s| s.tone)
            .collect();
        assert_eq!(tones, [Tone::Warn, Tone::Warn]);
        assert_eq!(step.record, None);
        // A second miss moves on without a record, as sounds do.
        let step = drill.attempt(Some(&with_pitch(2.5)), &normal());
        assert!(step.speech.starts_with("Let's move on"), "{}", step.speech);
        assert_eq!(drill.stage(), Stage::Recall);
        // A step in the right direction, or too small to be sure, is fine.
        let mut drill = Drill::new(Kind::Word, hashi(), None).unwrap();
        let step = drill.attempt(Some(&with_pitch(-3.0)), &normal());
        assert!(
            step.speech.contains("Now without my help"),
            "{}",
            step.speech
        );
        let mut drill = Drill::new(Kind::Word, hashi(), None).unwrap();
        let step = drill.attempt(Some(&with_pitch(0.4)), &normal());
        assert!(
            step.speech.contains("Now without my help"),
            "{}",
            step.speech
        );
    }

    #[test]
    fn pitch_is_described_by_its_shape() {
        let item = |text: &str, tones: &[bool]| DrillItem {
            key: text.into(),
            text: text.into(),
            kana: text.into(),
            romaji: String::new(),
            meaning: None,
            hint: None,
            fresh: false,
            tones: Some(tones.to_vec()),
        };
        assert_eq!(
            pitch_hint(&item("はし", &[true, false])),
            "「はし」 goes high, then low."
        );
        assert_eq!(
            pitch_hint(&item("はし", &[false, true])),
            "「はし」 starts low and rises."
        );
        assert_eq!(
            pitch_hint(&item("にほん", &[false, true, false])),
            "「にほん」 rises, then drops after 「ほ」."
        );
    }

    #[test]
    fn sounds_come_before_length_and_length_before_pitch() {
        let items = vec![DrillItem {
            key: "ゆっくり".into(),
            text: "ゆっくり".into(),
            kana: "ゆっくり".into(),
            romaji: "yukkuri".into(),
            meaning: None,
            hint: None,
            fresh: false,
            tones: Some(vec![false, true, true, true]),
        }];
        let wrong_pitch = crate::score::pitch::Pitch {
            tones: vec![false, true, true, true],
            steps: vec![Some(-3.0), None, None],
        };
        // Pitch alone.
        let mut check = said("ゆっくり", "ゆっくり");
        check.pitch = Some(wrong_pitch.clone());
        let mut drill = Drill::new(Kind::Word, items.clone(), None).unwrap();
        assert!(
            drill
                .attempt(Some(&check), &normal())
                .speech
                .starts_with("Sounds right. Pitch:")
        );
        // A too-short っ as well: the length is named first.
        check.lengths[1] = Some(crate::score::length::Measured {
            ratio: 0.1,
            fault: Fault::MissingPause,
        });
        let mut drill = Drill::new(Kind::Word, items.clone(), None).unwrap();
        let speech = drill.attempt(Some(&check), &normal()).speech;
        assert!(
            speech.starts_with("Close: add the little pause"),
            "{speech}"
        );
        // A wrong sound as well: the sound is named first.
        let mut wrong = said("ゆくり", "ゆっくり");
        wrong.pitch = Some(wrong_pitch);
        wrong.lengths[1] = check.lengths[1].clone();
        let mut drill = Drill::new(Kind::Word, items, None).unwrap();
        let speech = drill.attempt(Some(&wrong), &normal()).speech;
        assert!(
            speech.starts_with("Close: add the little pause"),
            "{speech}"
        );
        assert_eq!(
            wrong.verdict(&normal()),
            Verdict::Sound(1, &Fault::MissingPause)
        );
    }

    #[test]
    fn in_recall_a_pitch_only_miss_counts_as_right_and_is_kept_for_the_summary() {
        let mut drill = Drill::new(Kind::Word, hashi(), None).unwrap();
        drill.attempt(Some(&with_pitch(-3.0)), &normal());
        assert_eq!(drill.stage(), Stage::Recall);
        let step = drill.attempt(Some(&with_pitch(2.5)), &normal());
        assert_eq!(step.record, Some(("はし".into(), true)));
        assert_eq!(step.pitch_miss.as_deref(), Some("はし"));
        assert!(step.finished);
        assert!(step.speech.contains("1 of 1 right"), "{}", step.speech);
        assert!(
            step.speech.contains("Pitch to practise: 「はし」."),
            "{}",
            step.speech
        );
        assert_eq!(step.card.rows[0][0].tone, Tone::Warn);
        // Without a pitch miss the summary says nothing about pitch.
        let mut drill = Drill::new(Kind::Word, hashi(), None).unwrap();
        drill.attempt(Some(&with_pitch(-3.0)), &normal());
        let step = drill.attempt(Some(&with_pitch(-3.0)), &normal());
        assert!(!step.speech.contains("Pitch"), "{}", step.speech);
        assert_eq!(step.pitch_miss, None);
    }
}
