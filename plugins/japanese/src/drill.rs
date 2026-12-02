//! A drill that runs by itself, without the language model: Emily says an item, listens, grades
//! the attempt with the scorer and moves on. A drill is a queue of steps, each one item at one
//! stage:
//!
//! - **Meet**: the first meeting of a new kana. Emily says it and shows the shape hint; the
//!   learner repeats. Not recorded.
//! - **Repeat**: Emily says a word and shows it; the learner repeats. Not recorded: copying a
//!   sound is not knowing it.
//! - **Rule**: before the first pair of a dakuten or handakuten group, one fixed spoken line
//!   says what the marks do (「か」 becomes 「が」). It is listened to, never graded: whatever the
//!   learner says (but "again", "slower" and "I don't know", which say it again) moves on.
//! - **Contrast**: two kana that were mixed up before, side by side ("This is 「た」, this is
//!   「だ」. Say 「だ」."). Graded against the second one like any practice step, not recorded.
//! - **Recall**: a kana is shown without sound ("read this one"), or a word is asked by its
//!   English meaning. This is what the spaced review records.
//!
//! A word drill repeats every word, then recalls every word. A kana drill recalls the kana
//! already learned first (no repeat), then meets the new ones in groups of at most
//! [`GROUP`], recalling each group in reverse order of meeting. After a group, one contrast
//! step is added when the learner has often mixed one of its kana up with another (at most
//! [`MAX_CONTRASTS`] in a drill).
//!
//! A miss gets one more try with a precise hint; a second miss moves on. The learner can say
//! "again", "slower", "skip" or "I don't know" at any time.

use emily_plugin::{Card, Glyph, Segment, Tone};
use serde::{Deserialize, Serialize};

use crate::profile::KnownKana;
use crate::romaji;
use crate::rows;
use crate::score::{Check, Fault, Limits, Verdict, ctc};

/// What is being drilled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// Single hiragana: recall is reading the shape aloud.
    Kana,
    /// Words and phrases: recall is saying it from the English meaning.
    Word,
}

/// One item of a drill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// The most contrast steps in one drill.
pub const MAX_CONTRASTS: usize = 2;

/// What a step asks of the learner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    /// Meet a new kana: see its shape hint, say it after Emily.
    Meet,
    /// Say it after Emily.
    Repeat,
    /// Read it, or say it from the meaning.
    Recall,
    /// Hear what the marks of a dakuten or handakuten group do. Not graded.
    Rule,
    /// Two kana side by side that the learner mixes up; say the second.
    Contrast,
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
    /// The drill ended early without a result because the learner seemed to be doing
    /// something else (only with `finished`): it is kept, not counted.
    pub paused: bool,
    /// A wrong sound heard: (the kana asked for, the kana said), for the confusion log. At
    /// most once per kana in a drill.
    pub confusion: Option<(String, String)>,
    /// A contrast on this pair (the kana asked for, the kana it is mixed up with) was passed:
    /// the log can forget one mix-up.
    pub settled: Option<(String, String)>,
}

const PRAISE: [&str; 5] = ["Good.", "Nice.", "Yes, that's it.", "Well done.", "Right."];

/// A running drill.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Attempts in a row on this item that were not attempts at it at all.
    #[serde(default)]
    unrelated_run: u32,
    /// Short English-looking replies in a row on this item that scored as a wrong sound.
    #[serde(default)]
    unsure_run: u32,
    /// The kana group drilled (`k`, `dakuten-k`, ...), for the footer and the summary.
    #[serde(default)]
    set: Option<String>,
    /// The kana partner of each contrast step: (step position, the confused kana).
    #[serde(default)]
    contrasts: Vec<(usize, DrillItem)>,
    /// Kana recalled right, for the progress dots.
    #[serde(default)]
    right_keys: Vec<String>,
    /// The kana the learner has started, to tone down the others on a word card.
    #[serde(default)]
    known: Option<KnownKana>,
    /// Kana whose wrong sound was already logged in this drill.
    #[serde(default)]
    confused: Vec<String>,
    /// How many times the rule was said again because nothing was heard.
    #[serde(default)]
    rule_repeats: u32,
    /// Kana brought in only for a contrast and not due: practice, never recorded.
    #[serde(default)]
    practice_only: Vec<String>,
    /// What the end of the set offers next ("S to Z"), when "next" would start exactly that.
    #[serde(default)]
    next: Option<String>,
}

impl Drill {
    /// A drill over `items` (at least one). `credit` is the voice credit for the card footer.
    pub fn new(kind: Kind, items: Vec<DrillItem>, credit: Option<String>) -> Option<Self> {
        let steps = plan(kind, &items, &[]).steps;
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
            unrelated_run: 0,
            unsure_run: 0,
            set: None,
            contrasts: Vec::new(),
            right_keys: Vec::new(),
            known: None,
            confused: Vec::new(),
            rule_repeats: 0,
            practice_only: Vec::new(),
            next: None,
        })
    }

    /// Name the kana group drilled (`dakuten-k`) and add a contrast step after a group for each
    /// of `confusions` (the kana asked for, the kana it was mixed up with) whose first kana is in
    /// it, up to [`MAX_CONTRASTS`].
    pub fn planned(mut self, set: Option<String>, confusions: Vec<(String, DrillItem)>) -> Self {
        let planned = plan(self.kind, &self.items, &confusions);
        self.steps = planned.steps;
        self.contrasts = planned.contrasts;
        self.set = set;
        self
    }

    /// What "next" would start after this set (`S to Z`, `the rest of this row`); the end of the
    /// set names it. `None`: nothing is named.
    pub fn then(mut self, next: Option<String>) -> Self {
        self.next = next;
        self
    }

    /// These kana are practice only: a result on them is not recorded in the spaced review.
    pub fn practising(mut self, keys: Vec<String>) -> Self {
        self.practice_only = keys;
        self
    }

    /// The keys of the items, in order.
    pub fn keys(&self) -> Vec<String> {
        self.items.iter().map(|i| i.key.clone()).collect()
    }

    /// The kana group this drill is about.
    pub fn set(&self) -> Option<&str> {
        self.set.as_deref()
    }

    /// Tell the drill which kana the learner has started, so a word card can tone down the rest
    /// and the rare kana can name the one they sound like.
    pub fn knowing(mut self, known: KnownKana) -> Self {
        self.known = Some(known);
        self
    }

    /// Whether the kana `item` sounds like (じ for ぢ) is known or in this drill, so a note may
    /// name it.
    fn twin_known(&self, item: &DrillItem) -> bool {
        let Some(twin) = rows::twin_of(&item.text) else {
            return false;
        };
        self.known.as_ref().is_some_and(|k| k.contains(twin))
            || self.items.iter().any(|i| i.key == twin)
    }

    /// The kana a contrast step puts beside the current one.
    fn partner(&self) -> Option<&DrillItem> {
        self.contrasts
            .iter()
            .find(|(at, _)| *at == self.at)
            .map(|(_, item)| item)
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

    /// One short line for the model about where the drill is. The stable rules (what to do
    /// with a question, when to stop) are in the teaching rules, not here.
    pub fn note(&self) -> String {
        let stage = match self.stage() {
            Stage::Meet => "meet a new kana",
            Stage::Repeat => "repeat after me",
            Stage::Recall => "recall",
            Stage::Rule => "hear a rule (not graded; any reply moves on)",
            Stage::Contrast => "compare two kana",
        };
        let item = self.current();
        let shape = item.hint.as_ref().map_or(String::new(), |hint| {
            format!(" Shape hint for 「{}」: \"{hint}\".", item.text)
        });
        format!(
            "A drill runs by itself: step {} of {}, 「{}」, {stage}.{shape} Prompt: {}",
            self.at.min(self.steps.len() - 1) + 1,
            self.steps.len(),
            item.text,
            self.prompt()
        )
    }

    /// Is the answer still hidden from the learner (a recall that has not been revealed)?
    pub fn answer_hidden(&self) -> bool {
        self.stage() == Stage::Recall && !self.revealed
    }

    /// Forget the half-done try on the current item, for a drill that is picked up again.
    pub fn rewind(&mut self) {
        self.tries = 0;
        self.revealed = false;
        self.unrelated_run = 0;
        self.unsure_run = 0;
    }

    /// What to say, and show, when a saved drill is picked up again.
    pub fn resume_opening(&self) -> (String, Card) {
        let line = format!("We were on 「{}」. {}", self.current().text, self.prompt());
        (line, self.card(None))
    }

    /// The prompt for the current item.
    pub fn prompt(&self) -> String {
        let item = self.current();
        match (self.stage(), self.kind) {
            (Stage::Rule, _) => {
                let rule = rows::rule_for(&item.key).map_or_else(String::new, |(spoken, _)| spoken);
                format!("{rule} Say okay to go on.")
            }
            (Stage::Contrast, _) => match self.partner() {
                Some(other) => format!(
                    "This is 「{}」, this is 「{}」. Say 「{}」.",
                    other.text, item.text, item.text
                ),
                None => format!("Say 「{}」.", item.text),
            },
            (Stage::Meet, _) => meet_speech("New one", item, self.twin_known(item)),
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
        self.unsure_run = 0;
        if self.stage() == Stage::Rule {
            return self.acknowledge();
        }
        self.grade(check, limits)
    }

    /// A turn at the rule step: if nothing but noise was heard the rule is said again, once;
    /// anything else moves on.
    pub fn hear_rule(&mut self, said_something: bool) -> Step {
        if !said_something && self.rule_repeats == 0 {
            self.rule_repeats += 1;
            return self.say(self.prompt(), None, None);
        }
        self.acknowledge()
    }

    /// The learner heard the rule (said anything but a command): move on, nothing is graded.
    pub fn acknowledge(&mut self) -> Step {
        self.turns += 1;
        self.advance("Okay.".to_owned(), None)
    }

    /// Grade `check` (see [`Drill::attempt`]). Audio that is not an attempt at the item is not
    /// graded: it is asked for again, and the second time in a row the drill is paused.
    fn grade(&mut self, check: Option<&Check>, limits: &Limits) -> Step {
        self.turns += 1;
        let item = self.current().clone();
        let Some(check) = check.filter(|c| !c.heard.is_empty()) else {
            return self.not_an_attempt(&item, "I didn't catch that.");
        };
        let practice = self.stage() != Stage::Recall
            || self.revealed
            || self.practice_only.contains(&item.key);
        let verdict = check.verdict(limits);
        if verdict != Verdict::Unrelated {
            self.unrelated_run = 0;
        }
        match verdict {
            Verdict::Unrelated => {
                let lead = format!("That didn't sound like 「{}」.", item.text);
                self.not_an_attempt(&item, &lead)
            }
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
                let confusion = match (verdict, fault) {
                    (Verdict::Sound(..), Fault::Sound(said)) => {
                        Some((mora_text(&item.kana, mora), said.clone()))
                    }
                    _ => None,
                };
                let mut step = self.miss(&item, practice, hint, map);
                step.confusion = confusion
                    .filter(|(target, said)| target != said)
                    .filter(|(target, _)| !self.confused.contains(target));
                if let Some((target, _)) = &step.confusion {
                    self.confused.push(target.clone());
                }
                step
            }
        }
    }

    /// Ask for the current item again: "Say X." while meeting it, else the stage's prompt.
    fn ask(&self, item: &DrillItem) -> String {
        match self.stage() {
            Stage::Meet | Stage::Contrast => format!("Say 「{}」.", item.text),
            _ => self.prompt(),
        }
    }

    /// The audio was not an attempt at the item (a stray sound, another language, something
    /// said to someone else): nothing is graded or recorded. Ask again, and the second time in
    /// a row pause the drill instead of asking a third time.
    fn not_an_attempt(&mut self, item: &DrillItem, lead: &str) -> Step {
        self.unrelated_run += 1;
        if self.unrelated_run >= 2 {
            let card = Card {
                title: "Paused".to_owned(),
                ..self.card(None)
            };
            return Step {
                speech: "I'm not hearing the drill, so I'll pause it here. Tell me when you want \
                         to carry on."
                    .to_owned(),
                card,
                record: None,
                pitch_miss: None,
                finished: true,
                paused: true,
                confusion: None,
                settled: None,
            };
        }
        let ask = self.ask(item);
        self.say(format!("{lead} {ask}"), None, None)
    }

    /// A short reply the recogniser wrote as English ("Okay."). If the scorer heard kana and it
    /// was not a sound fault, it was an attempt (a length or pitch fault still means they tried)
    /// and is graded like one. A wrong sound is first only named ("I heard ..."), not counted;
    /// the second one in a row on the item is a normal miss, with the hint, so the drill never
    /// loops on it.
    pub fn unsure(&mut self, check: Option<&Check>, limits: &Limits) -> Step {
        let item = self.current().clone();
        let ask = self.ask(&item);
        if self.stage() == Stage::Rule {
            return self.acknowledge();
        }
        let Some(check) = check.filter(|c| !c.heard.is_empty()) else {
            return self.say(ask, None, None);
        };
        if matches!(check.verdict(limits), Verdict::Sound(..)) {
            self.unsure_run += 1;
            if self.unsure_run < 2 {
                return self.say(format!("I heard 「{}」. {ask}", check.heard), None, None);
            }
        } else {
            self.unsure_run = 0;
        }
        self.grade(Some(check), limits)
    }

    /// The attempt was right: praise it, record it in recall, move on.
    fn pass(&mut self, item: &DrillItem, practice: bool) -> Step {
        let praise = PRAISE[self.turns % PRAISE.len()];
        let record = (!practice).then(|| (item.key.clone(), true));
        // A kana brought back only for a contrast counts in the set but is not recorded.
        let shown_right = record.is_some()
            || (self.stage() == Stage::Recall
                && !self.revealed
                && self.practice_only.contains(&item.key));
        if shown_right {
            self.right += 1;
            self.right_keys.push(item.key.clone());
        }
        let lead = if self.stage() == Stage::Recall && !self.revealed {
            format!("{praise} 「{}」.", item.text)
        } else {
            praise.to_owned()
        };
        let settled = (self.stage() == Stage::Contrast)
            .then(|| self.partner().map(|p| (item.key.clone(), p.key.clone())))
            .flatten();
        let mut step = self.advance(lead, record);
        step.settled = settled;
        step
    }

    /// A miss: one more try with `hint` (and the mora `map`) in practice, then move on.
    fn miss(&mut self, item: &DrillItem, practice: bool, hint: String, map: Vec<Segment>) -> Step {
        self.tries += 1;
        if self.tries < 2 {
            if practice {
                return self.say(hint, Some(map), None);
            }
            if self.kind == Kind::Kana {
                // The answer is shown (the romaji), so this recall is a miss; what follows is
                // practice, like after "I don't know".
                self.revealed = true;
                self.tries = 0;
                self.missed.push(item.key.clone());
                let step = self.say(
                    format!("Not quite. It's 「{}」. Say it.", item.text),
                    None,
                    Some((item.key.clone(), false)),
                );
                return Step {
                    card: self.reveal_card(),
                    ..step
                };
            }
            return self.say("Not quite. Try once more.".to_owned(), None, None);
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
        if self.stage() == Stage::Rule {
            // Only "skip" moves on without hearing it; the rest is the rule once more.
            return match command {
                Command::Skip => self.acknowledge(),
                _ => self.say(self.prompt(), None, None),
            };
        }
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
        self.unrelated_run = 0;
        self.unsure_run = 0;
        self.rule_repeats = 0;
        let prev = self.stage();
        self.at += 1;
        if self.at < self.steps.len() {
            let next = self.transition(prev);
            return self.say(format!("{lead} {next}"), None, record);
        }
        // The end.
        let n = self.items.len();
        let name = self
            .set
            .as_deref()
            .filter(|_| self.kind == Kind::Kana)
            .map_or_else(
                || "set".to_owned(),
                |s| format!("{} set", rows::spoken_set(s)),
            );
        let mut end = format!("{lead} That's the {name}: {} of {n} right.", self.right);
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
        // A new kana that was skipped is still unstarted: "next" would start it again.
        let skipped = self.kind == Kind::Kana
            && self.items.iter().any(|i| {
                i.fresh && !self.right_keys.contains(&i.key) && !self.missed.contains(&i.key)
            });
        let next = self
            .next
            .as_deref()
            .map(|n| if skipped { "the rest of this row" } else { n });
        match next.filter(|_| self.kind == Kind::Kana) {
            Some(next) => end.push_str(&format!(
                " Next: {next}. Say \"next\" to go on, or \"again\" to practise this set once more."
            )),
            None => end.push_str(" More, or stop here?"),
        }
        Step {
            speech: end,
            card: self.summary_card(),
            record,
            pitch_miss: None,
            finished: true,
            paused: false,
            confusion: None,
            settled: None,
        }
    }

    /// What to say to start the current step, coming from a step at stage `prev`.
    fn transition(&self, prev: Stage) -> String {
        match self.stage() {
            Stage::Rule => self.prompt(),
            Stage::Contrast => format!("A quick comparison. {}", self.prompt()),
            Stage::Meet => {
                let first = !self.steps[..self.at].iter().any(|s| s.1 == Stage::Meet);
                if first && prev != Stage::Rule {
                    format!(
                        "Now some new ones. {}",
                        meet_speech("New one", self.current(), self.twin_known(self.current()))
                    )
                } else {
                    meet_speech(
                        "Next new one",
                        self.current(),
                        self.twin_known(self.current()),
                    )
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
            paused: false,
            confusion: None,
            settled: None,
        }
    }

    /// The card for the current item; `map` is the mora map of a miss.
    fn card(&self, map: Option<Vec<Segment>>) -> Card {
        if self.kind == Kind::Kana {
            return self.kana_card();
        }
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
            rows.push(self.word_text(item));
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
        Card {
            title: title.to_owned(),
            rows,
            footer: Some(self.footer_line()),
            ..Card::default()
        }
    }

    /// The word as a row of segments. Kana-only text the learner can not read yet has those
    /// kana in the warning tone; with kanji the reading goes above it, as before.
    fn word_text(&self, item: &DrillItem) -> Vec<Segment> {
        let known = self.known.as_ref().filter(|k| !k.is_empty());
        if let Some(known) = known.filter(|_| item.text == item.kana) {
            return known
                .runs(&item.text)
                .into_iter()
                .map(|(text, unknown)| {
                    plain(&text, if unknown { Tone::Warn } else { Tone::Normal })
                })
                .collect();
        }
        vec![Segment {
            text: item.text.clone(),
            ruby: (item.text != item.kana).then(|| item.kana.clone()),
            tone: Tone::Normal,
        }]
    }

    /// `K row → G · 3 of 8 · VOICEVOX:No.7`: where the learner is in the set, and the credit.
    fn footer_line(&self) -> String {
        let place = format!(
            "{} of {}",
            self.at.min(self.steps.len() - 1) + 1,
            self.steps.len()
        );
        let mut parts = Vec::new();
        if let Some(set) = self.set.as_deref().filter(|_| self.kind == Kind::Kana) {
            parts.push(rows::title(set));
        }
        parts.push(place);
        parts.extend(self.footer.clone());
        parts.join(" · ")
    }

    /// One glyph of a kana card, with its romaji under it when `caption` is set.
    fn glyph(text: &str, romaji: &str, caption: bool, tone: Tone) -> Glyph {
        Glyph {
            text: text.to_owned(),
            caption: caption.then(|| romaji.to_owned()),
            tone,
        }
    }

    /// A kana card: the shape big, so the learner sees it before reading anything. A meeting or
    /// a rule shows the plain kana and the marked one side by side (か → が) with their romaji;
    /// a recall shows only the glyph, and the romaji comes back after a miss or a reveal.
    fn kana_card(&self) -> Card {
        let item = self.current();
        let stage = self.stage();
        let plain_of = rows::plain_of(&item.text).map(|(c, _)| c.to_string());
        let (title, hero, arrow, mut rows) = match stage {
            Stage::Rule => {
                let line = rows::rule_for(&item.key).map(|(_, short)| short);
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
                let recall = stage == Stage::Recall && !self.revealed;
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
    fn pair_hero(&self, item: &DrillItem, plain: Option<&str>) -> (Vec<Glyph>, bool) {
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
    fn dots(&self) -> Vec<Tone> {
        self.items
            .iter()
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
    fn reveal_card(&self) -> Card {
        self.card(None)
    }

    fn summary_card(&self) -> Card {
        if self.kind == Kind::Kana {
            // One row of kana, coloured by how each went: eight rows would not fit.
            let row = self
                .items
                .iter()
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
                title: format!("{} of {} right", self.right, self.items.len()),
                rows: vec![row],
                footer: self.footer.clone(),
                dots: self.dots(),
                ..Card::default()
            };
        }
        let rows = self
            .items
            .iter()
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
                    plain(&item.text, tone),
                    plain(
                        &format!("  {}", item.meaning.as_deref().unwrap_or(&item.romaji)),
                        Tone::Dim,
                    ),
                ]
            })
            .collect();
        let mut rows: Vec<Vec<Segment>> = rows;
        if let Some(more) = self
            .items
            .len()
            .checked_sub(SUMMARY_ROWS)
            .filter(|n| *n > 0)
        {
            rows.push(vec![plain(&format!("and {more} more"), Tone::Dim)]);
        }
        Card {
            title: format!("{} of {} right", self.right, self.items.len()),
            rows,
            footer: self.footer.clone(),
            ..Card::default()
        }
    }
}

/// The most word rows a summary card lists (the card is only so tall).
const SUMMARY_ROWS: usize = 3;

/// The steps of a drill and the partner kana of each contrast step (by step position).
struct Planned {
    steps: Vec<(usize, Stage)>,
    contrasts: Vec<(usize, DrillItem)>,
}

/// The marked-kana family of a kana (the rule that goes with it), if it has one.
fn family(item: &DrillItem) -> Option<String> {
    rows::rule_for(&item.key).map(|(_, short)| short)
}

/// The order of the steps. Words: repeat all, then recall all. Kana: recall the ones already
/// learned, then meet the new ones in groups, recalling each group in reverse. A group of marked
/// kana (が, ざ, ぱ ...) never mixes two families and starts with that family's rule. After a
/// group, one contrast step for a kana in it that `confusions` asks for, up to
/// [`MAX_CONTRASTS`] in all.
fn plan(kind: Kind, items: &[DrillItem], confusions: &[(String, DrillItem)]) -> Planned {
    let all = 0..items.len();
    if kind == Kind::Word {
        let repeat = all.clone().map(|i| (i, Stage::Repeat));
        return Planned {
            steps: repeat.chain(all.map(|i| (i, Stage::Recall))).collect(),
            contrasts: Vec::new(),
        };
    }
    let (new, review): (Vec<usize>, Vec<usize>) = all.partition(|&i| items[i].fresh);
    let mut plan = Planned {
        steps: review.iter().map(|&i| (i, Stage::Recall)).collect(),
        contrasts: Vec::new(),
    };
    contrast_after(&mut plan, items, &review, confusions);
    // Runs of the same family, so a group never mixes the K and S marks.
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for &i in &new {
        match runs.last_mut() {
            Some(run) if family(&items[run[0]]) == family(&items[i]) => run.push(i),
            _ => runs.push(vec![i]),
        }
    }
    for run in &runs {
        if family(&items[run[0]]).is_some() {
            plan.steps.push((run[0], Stage::Rule));
        }
        for group in run.chunks(GROUP) {
            plan.steps.extend(group.iter().map(|&i| (i, Stage::Meet)));
            plan.steps
                .extend(group.iter().rev().map(|&i| (i, Stage::Recall)));
            contrast_after(&mut plan, items, group, confusions);
        }
    }
    plan
}

/// Add one contrast step after `group` if a wanted confusion is about one of its kana and the
/// drill has room left for it.
fn contrast_after(
    plan: &mut Planned,
    items: &[DrillItem],
    group: &[usize],
    confusions: &[(String, DrillItem)],
) {
    if plan.contrasts.len() >= MAX_CONTRASTS {
        return;
    }
    let taken = |key: &str| {
        plan.contrasts
            .iter()
            .any(|(at, _)| items[plan.steps[*at].0].key == key)
    };
    let found = confusions.iter().find_map(|(target, partner)| {
        let at = group.iter().copied().find(|&i| items[i].key == *target)?;
        (!taken(target)).then(|| (at, partner.clone()))
    });
    if let Some((item, partner)) = found {
        plan.contrasts.push((plan.steps.len(), partner));
        plan.steps.push((item, Stage::Contrast));
    }
}

/// `New one: 「た」. Looks like the letters t and a. Say 「た」.` (`intro` starts it).
fn meet_speech(intro: &str, item: &DrillItem, twin_known: bool) -> String {
    if let Some((base, circle)) = rows::plain_of(&item.text) {
        let marks = if circle { "the circle" } else { "the marks" };
        let note = rows::special_note(&item.text, twin_known)
            .map_or_else(String::new, |n| format!(" {n}"));
        return format!(
            "「{base}」 with {marks} is 「{}」.{note} Say 「{}」.",
            item.text, item.text
        );
    }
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
    fn an_unsure_reply_that_scores_fine_is_graded_like_an_attempt() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let step = drill.unsure(Some(&said("あ", "あ")), &normal());
        assert!(
            step.speech.contains("Next new one: 「い」."),
            "{}",
            step.speech
        );
    }

    #[test]
    fn an_unsure_reply_that_sounds_wrong_is_not_counted() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let before = drill.current().key.clone();
        let step = drill.unsure(Some(&said("い", "あ")), &normal());
        assert!(step.speech.starts_with("I heard 「"), "{}", step.speech);
        assert!(step.speech.ends_with("Say 「あ」."), "{}", step.speech);
        assert_eq!(step.record, None);
        assert_eq!(drill.current().key, before);
        assert_eq!(drill.tries, 0);
        // Nothing usable from the scorer: just ask again.
        let step = drill.unsure(None, &normal());
        assert_eq!(step.speech, "Say 「あ」.");
    }

    /// The audio of a lone small kana: nothing a learner would mean to say.
    fn stray(target: &str) -> Check {
        said("ゃ", target)
    }

    #[test]
    fn audio_that_is_not_an_attempt_is_not_graded_and_the_second_pauses_the_drill() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let step = drill.attempt(Some(&stray("あ")), &normal());
        assert_eq!(step.speech, "That didn't sound like 「あ」. Say 「あ」.");
        assert_eq!(
            (step.record, step.finished, step.paused),
            (None, false, false)
        );
        assert_eq!(drill.tries, 0);
        assert_eq!(drill.current().key, "あ");
        // A real attempt in between starts the count again.
        drill.attempt(Some(&said("い", "あ")), &normal());
        let step = drill.attempt(Some(&stray("あ")), &normal());
        assert!(!step.finished, "{}", step.speech);
        // Two in a row on the item: paused, nothing counted.
        let step = drill.attempt(Some(&stray("あ")), &normal());
        assert!(step.finished && step.paused, "{}", step.speech);
        assert_eq!(step.record, None);
        assert_eq!(step.card.title, "Paused");
        assert!(step.speech.contains("pause"), "{}", step.speech);
        assert_eq!(drill.right, 0);
    }

    #[test]
    fn a_new_item_starts_the_unrelated_count_again() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        drill.attempt(Some(&stray("あ")), &normal());
        drill.command(Command::Skip);
        let step = drill.attempt(Some(&stray("い")), &normal());
        assert!(!step.finished, "{}", step.speech);
    }

    #[test]
    fn two_wrong_sounds_heard_as_english_in_a_row_become_a_normal_miss() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let step = drill.unsure(Some(&said("い", "あ")), &normal());
        assert!(step.speech.starts_with("I heard 「"), "{}", step.speech);
        assert_eq!(drill.tries, 0);
        // The second: the hint of a normal first miss.
        let step = drill.unsure(Some(&said("い", "あ")), &normal());
        assert!(step.speech.starts_with("Close:"), "{}", step.speech);
        assert_eq!(drill.tries, 1);
        // The third: moved on.
        let step = drill.unsure(Some(&said("い", "あ")), &normal());
        assert!(step.speech.contains("Let's move on"), "{}", step.speech);
        assert_eq!(drill.current().key, "い");
        // A real attempt in between resets the run.
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        drill.unsure(Some(&said("い", "あ")), &normal());
        drill.attempt(Some(&said("い", "あ")), &normal());
        let step = drill.unsure(Some(&said("い", "あ")), &normal());
        assert!(step.speech.starts_with("I heard"), "{}", step.speech);
    }

    #[test]
    fn an_unsure_reply_that_is_no_attempt_is_asked_again_then_pauses() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let step = drill.unsure(Some(&stray("あ")), &normal());
        assert!(
            step.speech.starts_with("That didn't sound like"),
            "{}",
            step.speech
        );
        let step = drill.unsure(Some(&stray("あ")), &normal());
        assert!(step.paused);
    }

    #[test]
    fn a_saved_drill_is_picked_up_where_it_was() {
        let mut drill = Drill::new(Kind::Kana, kana_items(), Some("VOICEVOX:No.7".into())).unwrap();
        drill.attempt(Some(&said("あ", "あ")), &normal());
        drill.attempt(Some(&said("い", "あ")), &normal());
        let json = serde_json::to_string(&drill).unwrap();
        let mut back: Drill = serde_json::from_str(&json).unwrap();
        assert_eq!(back.current().key, "い");
        assert_eq!(back.tries, 1);
        back.rewind();
        assert_eq!(back.tries, 0);
        let (line, card) = back.resume_opening();
        assert!(
            line.starts_with("We were on 「い」. New one: 「い」."),
            "{line}"
        );
        assert_eq!(card.title, "New kana");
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
        assert!(step.card.rows.is_empty(), "recall shows only the kana");
        assert_eq!(step.card.hero.len(), 1);
        assert_eq!(step.card.hero[0].text, "い", "recall runs in reverse");
        assert_eq!(step.card.hero[0].caption, None, "no romaji while reading");
        assert_eq!(drill.stage(), Stage::Recall);

        let step = drill.attempt(Some(&said("い", "い")), &normal());
        assert_eq!(step.record, Some(("い".into(), true)));
        assert!(
            step.speech.contains("「い」."),
            "the answer is said: {}",
            step.speech
        );

        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        // The first miss shows the answer, so it is recorded as a miss there and then.
        assert_eq!(step.speech, "Not quite. It's 「あ」. Say it.");
        assert_eq!(step.record, Some(("あ".into(), false)));
        assert!(!step.finished);
        // What follows is practice: a hint, then moving on, nothing more recorded.
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert!(step.speech.starts_with("Close:"), "{}", step.speech);
        assert_eq!(step.record, None);
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(step.record, None);
        assert!(step.finished);
        assert!(step.speech.contains("Let's move on"), "{}", step.speech);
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
                    Stage::Rule => "U",
                    Stage::Contrast => "C",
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
        assert_eq!(card.hero[0].text, "あ");
        assert_eq!(card.hero[0].caption.as_deref(), Some("a"));
        assert!(!card.hero_arrow);
        assert_eq!(card.rows[0][0].text, hint);
        assert_eq!(card.rows[0][0].tone, Tone::Normal);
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
            meet_speech("New one", &item, false),
            "New one: 「あ」. Say 「あ」."
        );
        // A hint that already ends with a full stop does not get two.
        item.hint = Some("looks like the letters t and a.".into());
        assert_eq!(
            meet_speech("Next new one", &item, false),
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
        assert_eq!(drill.tries, 0);
        // Silence counts toward the pause like any other non-attempt.
        let step = drill.attempt(None, &normal());
        assert!(step.finished && step.paused, "{}", step.speech);
        assert_eq!(step.record, None);
        assert_eq!(drill.current().key, "あ");
    }

    #[test]
    fn an_answer_is_hidden_only_in_an_unrevealed_recall() {
        let mut drill = Drill::new(Kind::Kana, mixed(1, 0), None).unwrap();
        assert!(drill.answer_hidden());
        drill.command(Command::DontKnow);
        assert!(!drill.answer_hidden());
        let meet = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        assert!(!meet.answer_hidden());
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
    fn the_note_is_one_short_line_with_the_step_the_prompt_and_the_hint() {
        let drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        let note = drill.note();
        assert!(
            note.starts_with("A drill runs by itself: step 1 of 4, 「あ」, meet a new kana."),
            "{note}"
        );
        assert!(note.contains("Prompt: New one: 「あ」."), "{note}");
        assert!(note.ends_with("Say 「あ」."), "{note}");
        assert!(
            !note.contains("stop_drill"),
            "the rules say that, not the note"
        );
        assert!(note.len() < 400, "{note}");
        let hint = crate::hints::shape("あ").unwrap();
        assert!(
            note.contains(&format!("Shape hint for 「あ」: \"{hint}\"")),
            "{note}"
        );
        // Recall and word stages are named too.
        let review = Drill::new(Kind::Kana, mixed(1, 0), None).unwrap();
        assert!(
            review.note().contains("step 1 of 1, 「あ」, recall."),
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
        assert_eq!(step.card.hero[0].caption.as_deref(), Some("a"));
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

    /// Kana items straight from the pack: `fresh` ones are met, the others reviewed.
    fn pack_items(kana: &str, fresh: bool) -> Vec<DrillItem> {
        kana.chars()
            .map(|c| {
                let k = c.to_string();
                DrillItem {
                    key: k.clone(),
                    text: k.clone(),
                    kana: k.clone(),
                    romaji: romaji::to_romaji(&k),
                    meaning: None,
                    hint: crate::hints::shape(&k),
                    tones: None,
                    fresh,
                }
            })
            .collect()
    }

    fn partner(kana: &str) -> DrillItem {
        pack_items(kana, false).remove(0)
    }

    const K_RULE: &str =
        "Two small marks at the top right make a softer, buzzing sound. 「か」 becomes 「が」.";

    #[test]
    fn a_marked_group_starts_with_its_rule_and_each_family_has_its_own() {
        let drill = Drill::new(Kind::Kana, pack_items("がぎぐげござじず", true), None).unwrap();
        assert_eq!(
            queue(&drill),
            [
                "がU", "がM", "ぎM", "ぐM", "ぐR", "ぎR", "がR", "げM", "ごM", "ごR", "げR", "ざU",
                "ざM", "じM", "ずM", "ずR", "じR", "ざR"
            ]
        );
        let drill = Drill::new(Kind::Kana, pack_items("ぱぴ", true), None).unwrap();
        assert_eq!(
            drill.prompt(),
            "A small circle at the top right turns 「は」 into 「ぱ」. Say okay to go on."
        );
        // Kana that are only reviewed, and plain kana, have no rule.
        let review = Drill::new(Kind::Kana, pack_items("がぎ", false), None).unwrap();
        assert!(queue(&review).iter().all(|s| s.ends_with('R')));
        let plain = Drill::new(Kind::Kana, pack_items("かき", true), None).unwrap();
        assert_eq!(queue(&plain), ["かM", "きM", "きR", "かR"]);
    }

    #[test]
    fn the_rule_is_said_once_and_any_reply_moves_on_without_grading() {
        let mut drill = Drill::new(Kind::Kana, pack_items("がぎ", true), None).unwrap();
        let (opening, card) = drill.opening();
        assert_eq!(
            opening,
            format!("2 new kana today. {K_RULE} Say okay to go on.")
        );
        assert_eq!(card.title, "New rule");
        assert_eq!(card.rows[0][0].text, "かきくけこ \u{2192} がぎぐげご");
        // Saying nothing sensible, or the wrong sound, is not a miss: it moves on.
        let step = drill.attempt(Some(&said("い", "が")), &normal());
        assert_eq!(
            step.speech,
            "Okay. 「か」 with the marks is 「が」. Say 「が」."
        );
        assert_eq!(
            (step.record, drill.tries, drill.stage()),
            (None, 0, Stage::Meet)
        );
        // "Again", "slower" and "I don't know" hear it once more; "skip" moves on.
        let mut drill = Drill::new(Kind::Kana, pack_items("がぎ", true), None).unwrap();
        for command in [Command::Again, Command::Slower, Command::DontKnow] {
            let step = drill.command(command);
            assert!(step.speech.starts_with(K_RULE), "{}", step.speech);
            assert_eq!(drill.stage(), Stage::Rule);
        }
        drill.command(Command::Skip);
        assert_eq!(drill.stage(), Stage::Meet);
        // The same through "unsure" (a short reply the recogniser wrote as English).
        let mut drill = Drill::new(Kind::Kana, pack_items("がぎ", true), None).unwrap();
        let step = drill.unsure(None, &normal());
        assert!(step.speech.starts_with("Okay. 「か」"), "{}", step.speech);
        assert!(drill.note().contains("hear a rule") || drill.stage() == Stage::Meet);
    }

    #[test]
    fn marked_pairs_are_met_one_at_a_time_with_a_note_for_the_rare_ones() {
        let mut drill = Drill::new(Kind::Kana, pack_items("じ", true), None).unwrap();
        drill.command(Command::Skip);
        assert_eq!(
            drill.prompt(),
            "「し」 with the marks is 「じ」. It is said like the J in jam. Say 「じ」."
        );
        // Before じ and ず have been met, the rare ones do not name them.
        let mut drill = Drill::new(Kind::Kana, pack_items("ぢづ", true), None).unwrap();
        drill.command(Command::Skip);
        assert_eq!(
            drill.prompt(),
            "「ち」 with the marks is 「ぢ」. It is rare. Say 「ぢ」."
        );
        let mut drill = Drill::new(Kind::Kana, pack_items("ぢづ", true), None)
            .unwrap()
            .knowing(KnownKana::of(&["じ", "ず"]));
        drill.command(Command::Skip);
        assert_eq!(
            drill.prompt(),
            "「ち」 with the marks is 「ぢ」. It sounds just like 「じ」, and it is rare. Say 「ぢ」."
        );
        let step = drill.attempt(Some(&said("ぢ", "ぢ")), &normal());
        assert!(step.speech.ends_with("Say 「づ」."), "{}", step.speech);
        assert!(
            step.speech
                .contains("「つ」 with the marks is 「づ」. It sounds just like 「ず」")
        );
        let handa = Drill::new(Kind::Kana, pack_items("ぱ", true), None).unwrap();
        assert_eq!(
            Drill { at: 1, ..handa }.prompt(),
            "「は」 with the circle is 「ぱ」. Say 「ぱ」."
        );
    }

    #[test]
    fn a_meeting_shows_the_plain_and_the_marked_kana_big_side_by_side() {
        let mut drill = Drill::new(Kind::Kana, pack_items("が", true), None).unwrap();
        let rule = drill.card(None);
        assert_eq!(
            rule.hero
                .iter()
                .map(|g| g.text.as_str())
                .collect::<Vec<_>>(),
            ["か", "が"]
        );
        assert!(rule.hero_arrow);
        drill.command(Command::Skip);
        let meet = drill.card(None);
        assert_eq!(meet.title, "New kana");
        assert_eq!(meet.hero[0].caption.as_deref(), Some("ka"));
        assert_eq!(meet.hero[1].caption.as_deref(), Some("ga"));
        // The hint line sits below them.
        assert_eq!(meet.rows[0][0].text, crate::hints::shape("が").unwrap());
        assert_eq!(meet.rows[0][0].tone, Tone::Normal);
    }

    #[test]
    fn a_recall_card_is_only_the_glyph_and_the_romaji_comes_back_after_a_miss() {
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", false), None).unwrap();
        let card = drill.card(None);
        assert_eq!((card.hero.len(), card.hero[0].caption.clone()), (1, None));
        assert!(card.rows.is_empty());
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(step.speech, "Not quite. It's 「あ」. Say it.");
        assert_eq!(step.card.hero[0].caption.as_deref(), Some("a"));
        // A right second try is practice: the miss stands.
        let step = drill.attempt(Some(&said("あ", "あ")), &normal());
        assert_eq!(step.record, None);
        assert_eq!(drill.right, 0);
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", false), None).unwrap();
        let step = drill.command(Command::DontKnow);
        assert_eq!(step.card.hero[0].caption.as_deref(), Some("a"));
    }

    #[test]
    fn a_wrong_sound_is_reported_as_a_confusion() {
        let mut drill = Drill::new(Kind::Kana, pack_items("だ", false), None).unwrap();
        let step = drill.attempt(Some(&said("た", "だ")), &normal());
        assert_eq!(step.confusion, Some(("だ".to_owned(), "た".to_owned())));
        let step = drill.attempt(Some(&said("だ", "だ")), &normal());
        assert_eq!(step.confusion, None);
    }

    #[test]
    fn a_contrast_follows_the_group_and_is_graded_but_not_recorded() {
        let wanted = vec![("だ".to_owned(), partner("た"))];
        let drill = Drill::new(Kind::Kana, pack_items("たちつてとなにぬねの", true), None)
            .unwrap()
            .planned(Some("t".into()), wanted.clone());
        // No group has だ: nothing is added.
        assert!(!queue(&drill).iter().any(|s| s.ends_with('C')));
        let mut drill = Drill::new(Kind::Kana, pack_items("あいだ", false), None)
            .unwrap()
            .planned(None, wanted);
        assert_eq!(queue(&drill), ["あR", "いR", "だR", "だC"]);
        drill.attempt(Some(&said("あ", "あ")), &normal());
        drill.attempt(Some(&said("い", "い")), &normal());
        let step = drill.attempt(Some(&said("だ", "だ")), &normal());
        assert!(
            step.speech
                .ends_with("A quick comparison. This is 「た」, this is 「だ」. Say 「だ」."),
            "{}",
            step.speech
        );
        assert_eq!(step.record, Some(("だ".into(), true)));
        let card = step.card;
        assert_eq!(card.title, "Compare");
        assert_eq!(
            card.hero
                .iter()
                .map(|g| (g.text.as_str(), g.caption.as_deref()))
                .collect::<Vec<_>>(),
            [("た", Some("ta")), ("だ", Some("da"))]
        );
        assert!(!card.hero_arrow);
        // Said the other one: graded against だ, a hint, a confusion, still nothing recorded.
        let step = drill.attempt(Some(&said("た", "だ")), &normal());
        assert!(step.speech.starts_with("Close:"), "{}", step.speech);
        assert_eq!(step.confusion, Some(("だ".to_owned(), "た".to_owned())));
        let step = drill.attempt(Some(&said("だ", "だ")), &normal());
        assert_eq!(step.record, None);
        assert!(
            step.finished && step.speech.contains("3 of 3 right"),
            "{}",
            step.speech
        );
    }

    #[test]
    fn a_drill_has_at_most_two_contrasts_one_per_group() {
        let wanted = vec![
            ("あ".to_owned(), partner("お")),
            ("い".to_owned(), partner("り")),
            ("う".to_owned(), partner("く")),
            ("え".to_owned(), partner("せ")),
        ];
        // Four groups of one kana (a review, then three fresh groups of at most three).
        let drill = Drill::new(Kind::Kana, mixed(1, 8), None)
            .unwrap()
            .planned(None, wanted);
        let contrasts = queue(&drill).iter().filter(|s| s.ends_with('C')).count();
        assert_eq!(contrasts, MAX_CONTRASTS);
        assert_eq!(drill.contrasts.len(), 2);
        // One kana is never contrasted twice.
        let twice = vec![
            ("あ".to_owned(), partner("お")),
            ("あ".to_owned(), partner("い")),
        ];
        let drill = Drill::new(Kind::Kana, mixed(1, 0), None)
            .unwrap()
            .planned(None, twice);
        assert_eq!(queue(&drill), ["あR", "あC"]);
    }

    #[test]
    fn dots_footer_and_the_end_of_the_set_say_where_it_stands() {
        let mut drill = Drill::new(
            Kind::Kana,
            pack_items("がぎぐげご", false),
            Some("VOICEVOX:No.7".into()),
        )
        .unwrap()
        .planned(Some("dakuten-k".into()), Vec::new())
        .then(Some("S to Z".into()));
        let card = drill.card(None);
        assert_eq!(card.dots, vec![Tone::Dim; 5]);
        assert_eq!(
            card.footer.as_deref(),
            Some("K row \u{2192} G · 1 of 5 · VOICEVOX:No.7")
        );
        drill.attempt(Some(&said("が", "が")), &normal());
        drill.command(Command::DontKnow);
        let step = drill.attempt(Some(&said("ぎ", "ぎ")), &normal());
        assert_eq!(step.record, None, "revealed, so practice");
        drill.attempt(Some(&said("ぐ", "ぐ")), &normal());
        drill.attempt(Some(&said("げ", "げ")), &normal());
        let card = drill.card(None);
        assert_eq!(
            card.dots,
            [Tone::Good, Tone::Bad, Tone::Good, Tone::Good, Tone::Dim]
        );
        let step = drill.attempt(Some(&said("ご", "ご")), &normal());
        assert!(step.finished);
        assert!(
            step.speech.contains("That's the K-to-G set: 4 of 5 right."),
            "{}",
            step.speech
        );
        assert!(
            step.speech.ends_with(
                "Next: S to Z. Say \"next\" to go on, or \"again\" to practise this set once more."
            ),
            "{}",
            step.speech
        );
        // A plain row says "row", and the last row has no next one.
        let mut drill = Drill::new(Kind::Kana, pack_items("か", false), None)
            .unwrap()
            .planned(Some("k".into()), Vec::new())
            .then(Some("the S row".into()));
        let step = drill.attempt(Some(&said("か", "か")), &normal());
        assert!(
            step.speech.contains("That's the K row set: 1 of 1 right."),
            "{}",
            step.speech
        );
        assert!(
            step.speech.contains("Next: the S row. Say \"next\""),
            "{}",
            step.speech
        );
    }

    #[test]
    fn a_word_card_tones_down_kana_the_learner_has_not_started() {
        let mut item = hashi().remove(0);
        item.fresh = false;
        let known = KnownKana::of(&["は"]);
        let drill = Drill::new(Kind::Word, vec![item.clone()], None)
            .unwrap()
            .knowing(known);
        let card = drill.card(None);
        let tones: Vec<(&str, Tone)> = card.rows[0]
            .iter()
            .map(|s| (s.text.as_str(), s.tone))
            .collect();
        assert_eq!(tones, [("は", Tone::Normal), ("し", Tone::Warn)]);
        // Nothing known (an old saved drill): no colouring at all.
        let drill = Drill::new(Kind::Word, vec![item], None).unwrap();
        assert_eq!(drill.card(None).rows[0].len(), 1);
    }

    #[test]
    fn a_wrong_sound_is_logged_once_per_kana_in_a_drill() {
        let mut drill = Drill::new(Kind::Kana, pack_items("だ", false), None).unwrap();
        let first = drill.attempt(Some(&said("た", "だ")), &normal());
        assert!(first.confusion.is_some());
        // The same slip again, now in practice, is not logged a second time.
        let second = drill.attempt(Some(&said("た", "だ")), &normal());
        assert_eq!(second.confusion, None);
    }

    #[test]
    fn a_passed_contrast_settles_the_pair() {
        let mut drill = Drill::new(Kind::Kana, pack_items("だ", false), None)
            .unwrap()
            .planned(None, vec![("だ".to_owned(), partner("た"))]);
        drill.attempt(Some(&said("だ", "だ")), &normal());
        assert_eq!(drill.stage(), Stage::Contrast);
        let wrong = drill.attempt(Some(&said("た", "だ")), &normal());
        assert_eq!(wrong.settled, None);
        let step = drill.attempt(Some(&said("だ", "だ")), &normal());
        assert_eq!(step.settled, Some(("だ".to_owned(), "た".to_owned())));
    }

    #[test]
    fn noise_at_a_rule_says_it_again_once_and_words_move_on() {
        let mut drill = Drill::new(Kind::Kana, pack_items("が", true), None).unwrap();
        let step = drill.hear_rule(false);
        assert!(step.speech.starts_with(K_RULE), "{}", step.speech);
        assert_eq!(drill.stage(), Stage::Rule);
        let step = drill.hear_rule(false);
        assert!(step.speech.starts_with("Okay."), "{}", step.speech);
        assert_eq!(drill.stage(), Stage::Meet);
        let mut drill = Drill::new(Kind::Kana, pack_items("が", true), None).unwrap();
        drill.hear_rule(true);
        assert_eq!(drill.stage(), Stage::Meet);
    }

    #[test]
    fn a_kana_card_never_gets_a_mora_map_and_every_hint_fits_two_lines() {
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", true), None).unwrap();
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert!(step.speech.starts_with("Close:"), "{}", step.speech);
        // Only the hint row, never the map under it.
        assert_eq!(step.card.rows.len(), 1);
        assert_eq!(
            step.card.rows[0][0].text,
            crate::hints::shape("あ").unwrap()
        );
        for kana in crate::content::pack().hiragana() {
            if let Some(hint) = crate::hints::shape(&kana.char) {
                assert!(hint.chars().count() <= 70, "{}: {hint}", kana.char);
            }
        }
    }

    #[test]
    fn the_summary_card_fits_whatever_the_set_size() {
        let mut drill =
            Drill::new(Kind::Kana, pack_items("あいうえおかきく", false), None).unwrap();
        let mut last = drill.command(Command::Skip);
        while !last.finished {
            last = drill.attempt(Some(&said("あ", "あ")), &normal());
            if drill.at < drill.steps.len() {
                let item = drill.current().kana.clone();
                last = drill.attempt(Some(&said(&item, &item)), &normal());
            }
        }
        assert_eq!(last.card.rows.len(), 1, "one row of kana");
        assert_eq!(last.card.dots.len(), 8);
        // Words: a few rows and a count of the rest.
        let items: Vec<DrillItem> = ["あ", "い", "う", "え", "お", "か"]
            .iter()
            .map(|k| DrillItem {
                key: (*k).into(),
                text: (*k).into(),
                kana: (*k).into(),
                romaji: romaji::to_romaji(k),
                meaning: Some("x".into()),
                hint: None,
                tones: None,
                fresh: false,
            })
            .collect();
        let drill = Drill::new(Kind::Word, items, None).unwrap();
        let card = drill.summary_card();
        assert_eq!(card.rows.len(), SUMMARY_ROWS + 1);
        assert_eq!(card.rows[SUMMARY_ROWS][0].text, "and 3 more");
    }

    #[test]
    fn a_kana_brought_back_for_a_contrast_counts_but_is_not_recorded() {
        let mut drill = Drill::new(Kind::Kana, pack_items("だ", false), None)
            .unwrap()
            .practising(vec!["だ".to_owned()]);
        let step = drill.attempt(Some(&said("だ", "だ")), &normal());
        assert_eq!(step.record, None);
        assert_eq!(drill.right, 1);
        // A miss is not a recorded miss either.
        let mut drill = Drill::new(Kind::Kana, pack_items("だ", false), None)
            .unwrap()
            .practising(vec!["だ".to_owned()]);
        let step = drill.attempt(Some(&said("た", "だ")), &normal());
        assert_eq!(step.record, None);
        assert!(step.speech.starts_with("Close:"), "{}", step.speech);
    }

    #[test]
    fn a_skipped_new_kana_makes_the_end_line_offer_the_rest_of_the_row() {
        let make = || {
            Drill::new(Kind::Kana, pack_items("かき", true), None)
                .unwrap()
                .planned(Some("k".into()), Vec::new())
                .then(Some("the S row".into()))
        };
        let mut drill = make();
        let mut step = drill.command(Command::Skip);
        while !step.finished {
            step = drill.command(Command::Skip);
        }
        assert!(
            step.speech.contains("Next: the rest of this row. Say"),
            "{}",
            step.speech
        );
        // Nothing skipped: the named row stands.
        let mut drill = make();
        let mut step = drill.attempt(Some(&said("か", "か")), &normal());
        for kana in ["き", "き", "か"] {
            step = drill.attempt(Some(&said(kana, kana)), &normal());
        }
        assert!(
            step.finished && step.speech.contains("Next: the S row. Say"),
            "{}",
            step.speech
        );
    }
}
