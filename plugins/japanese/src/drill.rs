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
//! A word drill takes the words in groups of [`WORD_GROUP`]: it repeats each word of a group, then
//! recalls them. A kana drill recalls the kana
//! already learned first (no repeat), then meets the new ones in groups of at most
//! [`GROUP`], recalling each group in reverse order of meeting. After a group, one contrast
//! step is added when the learner has often mixed one of its kana up with another (at most
//! [`MAX_CONTRASTS`] in a drill).
//!
//! - **Retry**: a recall that was missed is asked once more, without help, at the end of the drill.
//!   Practice only: the miss is already recorded.
//!
//! A miss gets one more try with a precise hint; a second miss moves on. A word recall is helped
//! first (its first sound), then shown. The second miss of an item adds a short tip on how to make
//! the sound. A result that was only just short of a miss is not counted: the learner is asked
//! once more. The learner can say "again", "slower", "skip", "I don't know" or "I said it right"
//! at any time.

use std::collections::BTreeMap;

use emily_plugin::{Card, Glyph, Segment, Tone};
use serde::{Deserialize, Serialize};

use crate::profile::KnownKana;
use crate::romaji;
use crate::rows;
use crate::score::{Check, Fault, Limits, Verdict, ctc};
use crate::tips;

/// What is being drilled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// Single kana (hiragana or katakana): recall is reading the shape aloud.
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
    /// The reading in hiragana: what is scored (a katakana kana is read the same way).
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

/// How many words are repeated before they are recalled.
pub const WORD_GROUP: usize = 3;

/// A competing wrong sound that wins by this share of the margin, but not by the whole margin, is
/// too close to call: the learner is asked once more and nothing is recorded.
const GREY_SHARE: f64 = 0.7;

/// A kana set is passed, and the next one offered, when this share (3 in 4) of it was right.
const PASS_NUM: u32 = 3;
const PASS_DEN: u32 = 4;

/// The whole sentences a drill says again and again, each exactly as it is spoken (replies are
/// spoken a sentence at a time), so they can be made ready ahead. None has a kana, a number or
/// a name in it: only lines that never vary.
pub const FIXED_LINES: &[&str] = &[
    "Good.",
    "Nice.",
    "Yes, that's it.",
    "Well done.",
    "Right.",
    "Okay.",
    "Not quite.",
    "Say it.",
    "Try again.",
    "Once more?",
    "I'm not sure.",
    "I didn't catch that.",
    "That didn't sound like an answer.",
    "Read the one on the screen.",
    "Now without my help: read each one aloud.",
    "Now some new ones.",
    "A quick comparison.",
    "Once more for the ones you missed.",
    "Say okay to go on.",
    "Okay, skipping that one.",
    "Okay, counted as right.",
    "I'll listen more carefully for that one.",
    "I have nothing to take back.",
    "I'm not hearing the drill, so I'll pause it here.",
    "Tell me when you want to carry on.",
    "More, or stop here?",
    "Let's go over this set once more before moving on.",
];

/// The most pairs "I said it right" may loosen the tuning of in one drill.
pub const MAX_LOOSENED: usize = 3;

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
    /// A recall that was missed, asked once more at the end. Practice: not recorded again.
    Retry,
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
    /// "I said it right": take the last miss back.
    SaidRight,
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
    /// The learner said the last miss was right and it was a wrong sound on a one-mora kana: the
    /// pair (`が>あ`) the tuning may judge more gently, within this drill's limits.
    pub loosen: Option<String>,
    /// The learner said the last miss was right: the miss recorded for `record` is taken back
    /// before the right result in `record` is saved.
    pub retract: bool,
}

/// How the last miss was counted, to take it back when the learner says it was right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum MissKind {
    /// Practice: nothing was recorded.
    Practice,
    /// A word recall helped with its first sound: nothing was recorded yet.
    Pending,
    /// The miss was recorded (the answer was shown).
    Recorded,
}

/// The last miss of the drill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct LastMiss {
    key: String,
    kind: MissKind,
    /// The step it was missed at (the same item may come again at another step).
    stage: Stage,
    /// The wrong sound it was, for a one-mora kana: the pair and its gain before tuning.
    #[serde(default)]
    pair: Option<(String, f64)>,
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
    /// Misses of each item in this drill, across its steps: the second one earns a tip.
    #[serde(default)]
    miss_counts: BTreeMap<String, u32>,
    /// The items whose tip was already said.
    #[serde(default)]
    tipped: Vec<String>,
    /// The daily limit of new kana is reached: the set ends without offering the next one.
    #[serde(default)]
    limit_reached: bool,
    /// The current item was already asked once more because it was too close to call.
    #[serde(default)]
    grey_used: bool,
    /// The last miss, until something else is graded.
    #[serde(default)]
    last_miss: Option<LastMiss>,
    /// What to say for a word whose voice reading is not the scored one: (key, kana).
    #[serde(default)]
    spoken: Vec<(String, String)>,
    /// The pairs the tuning was loosened for in this drill: one each, three at most.
    #[serde(default)]
    loosened: Vec<String>,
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
            miss_counts: BTreeMap::new(),
            tipped: Vec::new(),
            limit_reached: false,
            grey_used: false,
            last_miss: None,
            spoken: Vec::new(),
            loosened: Vec::new(),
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

    /// Say these kana instead of the text of the word with that key (the voice would read the
    /// text another way than the one scored).
    pub fn speaking(mut self, spoken: Vec<(String, String)>) -> Self {
        self.spoken = spoken;
        self
    }

    /// What is spoken for `item`: its kana when the voice would misread the text, else the text.
    fn said<'a>(&'a self, item: &'a DrillItem) -> &'a str {
        self.spoken
            .iter()
            .find(|(key, _)| *key == item.key)
            .map_or(item.text.as_str(), |(_, kana)| kana.as_str())
    }

    /// The day's allowance of new kana is used up by this set: the end does not offer a next one.
    pub fn limited(mut self, reached: bool) -> Self {
        self.limit_reached = reached;
        self
    }

    /// Whether the set was passed: at least 3 in 4 of its items right.
    pub fn passed(&self) -> bool {
        self.right * PASS_DEN >= self.items.len() as u32 * PASS_NUM
    }

    /// The drill is going badly: two pairs were disputed, or five kana were missed. The voice
    /// check is offered then.
    pub fn struggling(&self) -> bool {
        self.loosened.len() >= 2 || self.missed.len() >= 5
    }

    /// Whether this drills single kana (not words): tuning to the voice is for those only.
    pub fn is_kana(&self) -> bool {
        self.kind == Kind::Kana
    }

    /// The script of the kana drilled, from its set or its items; `None` for a mix.
    pub fn script(&self) -> Option<crate::rows::Script> {
        use crate::rows::Script;
        if self.kind != Kind::Kana {
            return None;
        }
        if let Some(set) = &self.set {
            return Some(Script::of_row(set));
        }
        let mut scripts = self
            .items
            .iter()
            .filter_map(|i| i.key.chars().next())
            .map(|c| {
                if romaji::is_katakana(c) {
                    Script::Katakana
                } else {
                    Script::Hiragana
                }
            });
        let first = scripts.next()?;
        scripts.all(|s| s == first).then_some(first)
    }

    /// Is the answer being waited for one short sound: a meeting, a recall or a retry of a
    /// one-mora kana? A rule, a contrast or a word is not.
    pub fn expects_short_answer(&self) -> bool {
        self.kind == Kind::Kana
            && self.at < self.steps.len()
            && matches!(self.stage(), Stage::Meet | Stage::Recall | Stage::Retry)
            && ctc::moras(&ctc::to_hiragana(&self.current().kana)).len() == 1
    }

    /// Whether the learner may say the last miss was right.
    pub fn disputable(&self) -> bool {
        self.last_miss.is_some()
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
            (Kind::Word, Stage::Repeat) => {
                format!("Repeat after me: 「{}」.", self.said(self.current()))
            }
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
            Stage::Retry => "recall again (missed earlier)",
            Stage::Rule => "hear a rule (not graded; any reply moves on)",
            Stage::Contrast => "compare two kana",
        };
        let item = self.current();
        let shape = item.hint.as_ref().map_or(String::new(), |hint| {
            format!(" Shape hint for 「{}」: \"{hint}\".", item.text)
        });
        format!(
            "A drill runs by itself: step {} of {}, 「{}」, {stage}.{shape} Prompt: {} \
             The drill grades and counts: never score attempts yourself.",
            self.at.min(self.steps.len() - 1) + 1,
            self.steps.len(),
            self.said(item),
            self.prompt()
        )
    }

    /// Is the answer still hidden from the learner (a recall that has not been revealed)?
    pub fn answer_hidden(&self) -> bool {
        self.recalling()
    }

    /// A recall (or a retry) whose answer has not been shown yet.
    fn recalling(&self) -> bool {
        matches!(self.stage(), Stage::Recall | Stage::Retry) && !self.revealed
    }

    /// Forget the half-done try on the current item, for a drill that is picked up again.
    pub fn rewind(&mut self) {
        self.tries = 0;
        self.revealed = false;
        self.unrelated_run = 0;
        self.unsure_run = 0;
        self.grey_used = false;
        self.last_miss = None;
    }

    /// What to say, and show, when a saved drill is picked up again.
    pub fn resume_opening(&self) -> (String, Card) {
        let line = format!(
            "We were on 「{}」. {}",
            self.said(self.current()),
            self.prompt()
        );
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
            (Stage::Repeat, _) => format!("Say 「{}」.", self.said(item)),
            (Stage::Recall | Stage::Retry, Kind::Kana) => "Read the one on the screen.".to_owned(),
            (Stage::Recall | Stage::Retry, Kind::Word) => format!(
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
        let practice = self.is_practice(&item);
        let verdict = check.verdict(limits);
        if verdict != Verdict::Unrelated {
            self.unrelated_run = 0;
        }
        match verdict {
            Verdict::Unrelated => {
                // A recall has not shown the answer: do not name it.
                let lead = if self.recalling() {
                    "That didn't sound like an answer.".to_owned()
                } else {
                    format!("That didn't sound like 「{}」.", self.said(&item))
                };
                self.not_an_attempt(&item, &lead)
            }
            Verdict::Fine => match self.too_close_to_call(check, limits) {
                Some(step) => step,
                None => self.pass(&item, practice),
            },
            Verdict::Pitch(_) if !practice => {
                self.pitch_missed.push(item.key.clone());
                let mut step = self.pass(&item, practice);
                step.pitch_miss = Some(item.key);
                step
            }
            Verdict::Pitch(fault) => {
                let said = format!(
                    "Sounds right. Pitch: {}",
                    pitch_hint(&item, self.said(&item))
                );
                let hint = format!("{said} Again: 「{}」.", self.said(&item));
                let map = mora_map(&item, &[fault.from, fault.to], Tone::Warn);
                self.miss(&item, practice, hint, map, None)
            }
            Verdict::Sound(mora, fault) | Verdict::Length(mora, fault) => {
                // The second miss of an item says how to make the sound, while it can try again.
                let second = self.miss_counts.get(&item.key).copied().unwrap_or(0) >= 1
                    && !self.tipped.contains(&item.key);
                let tip = second
                    .then(|| tips::tip(&mora_text(&item.kana, mora), fault))
                    .flatten();
                let hint = sound_hint(&item, self.said(&item), mora, fault, tip.as_deref());
                let map = mora_map(&item, &[mora], Tone::Bad);
                let confusion = match (verdict, fault) {
                    (Verdict::Sound(..), Fault::Sound(said)) => {
                        Some((item_mora(&item, mora), in_script(&item, said)))
                    }
                    _ => None,
                };
                let pair = self.pair_of(&item, mora, fault, check);
                let mut step = self.miss(&item, practice, hint, map, tip);
                if let (Some(pair), Some(miss)) = (pair, self.last_miss.as_mut())
                    && miss.key == item.key
                    && miss.pair.is_none()
                {
                    miss.pair = Some(pair);
                }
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

    /// The wrong sound of a miss on a one-mora kana: its pair (`が>あ`) and the gain it had
    /// before tuning. `None` for a longer target, or a fault that is not a wrong sound.
    fn pair_of(
        &self,
        item: &DrillItem,
        mora: usize,
        fault: &Fault,
        check: &Check,
    ) -> Option<(String, f64)> {
        let Fault::Sound(said) = fault else {
            return None;
        };
        // Tuning is for single kana: not for a one-mora word (木, 火) or a particle.
        if self.kind != Kind::Kana || ctc::moras(&ctc::to_hiragana(&item.kana)).len() != 1 {
            return None;
        }
        let pair = crate::score::tune::pair_key(&item.kana, said);
        let raw = check
            .picked
            .as_ref()
            .filter(|p| p.pair == pair)
            .map_or_else(|| check.moras[mora].0, |p| p.raw);
        Some((pair, raw))
    }

    /// Whether the current step is practice (nothing is recorded): a step that is not a recall, a
    /// retry, a recall after the answer was shown, or a kana that is not due.
    fn is_practice(&self, item: &DrillItem) -> bool {
        self.stage() != Stage::Recall || self.revealed || self.practice_only.contains(&item.key)
    }

    /// A right-sounding attempt where a competing wrong sound came close to winning: the learner
    /// is asked once more (once per item) and nothing is counted. `None` when it is clearly right,
    /// or was already asked once.
    fn too_close_to_call(&mut self, check: &Check, limits: &Limits) -> Option<Step> {
        if self.grey_used || check.worst(limits.margin * GREY_SHARE).is_none() {
            return None;
        }
        self.grey_used = true;
        let ask = format!("I'm not sure. I heard 「{}」. Once more?", check.heard);
        Some(self.say(ask, None, None))
    }

    /// Ask for the current item again: "Say X." while meeting it, else the stage's prompt.
    fn ask(&self, item: &DrillItem) -> String {
        match self.stage() {
            Stage::Meet | Stage::Contrast => format!("Say 「{}」.", self.said(item)),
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
                loosen: None,
                retract: false,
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
        self.last_miss = None;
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
        let lead = if self.recalling() {
            format!("{praise} 「{}」.", self.said(item))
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

    /// A miss. Practice: one more try with `hint` (and the mora `map`), then move on. A recall of
    /// a kana shows the answer at once; a recall of a word is first helped with its first sound,
    /// then shown. `tip` is the tip for the second miss of the item, if there is one.
    fn miss(
        &mut self,
        item: &DrillItem,
        practice: bool,
        hint: String,
        map: Vec<Segment>,
        tip: Option<String>,
    ) -> Step {
        self.tries += 1;
        let stage = self.stage();
        *self.miss_counts.entry(item.key.clone()).or_insert(0) += 1;
        // A tip is only said where the learner can try again; the hint carries it already.
        if tip.is_some() && (!practice || self.tries < 2) {
            self.tipped.push(item.key.clone());
        }
        let tip = tip.map_or_else(String::new, |t| format!(" Tip: {t}"));
        let key = item.key.clone();
        let said = self.said(item).to_owned();
        if practice {
            if self.tries < 2 {
                self.note_practice_miss(key, stage);
                return self.say(hint, Some(map), None);
            }
            let lead = format!("Let's move on; we'll come back to 「{said}」.");
            let step = self.advance(lead, None);
            // Only the last item of the drill can still be disputed once the drill moved on.
            if self.at >= self.steps.len() {
                self.note_practice_miss(key, stage);
            }
            return step;
        }
        if self.kind == Kind::Word && self.tries < 2 {
            self.last_miss = Some(LastMiss {
                key,
                kind: MissKind::Pending,
                stage,
                pair: None,
            });
            return self.say(
                format!("Not quite. {} Try again.{tip}", word_hint(item)),
                None,
                None,
            );
        }
        // The answer is shown, so this recall is a miss; what follows is practice, like after
        // "I don't know", and the item comes back once more at the end.
        self.reveal_miss(item);
        self.last_miss = Some(LastMiss {
            key: item.key.clone(),
            kind: MissKind::Recorded,
            stage,
            pair: None,
        });
        let step = self.say(
            format!("Not quite. It's 「{said}」. Say it.{tip}"),
            None,
            Some((item.key.clone(), false)),
        );
        Step {
            card: self.reveal_card(),
            ..step
        }
    }

    /// Remember a practice miss of `key`. If the miss of the same item that was recorded is still
    /// the last one, it stays: that is the one "I said it right" takes back.
    fn note_practice_miss(&mut self, key: String, stage: Stage) {
        let recorded = self
            .last_miss
            .as_ref()
            .is_some_and(|m| m.key == key && m.kind == MissKind::Recorded);
        if !recorded {
            self.last_miss = Some(LastMiss {
                key,
                kind: MissKind::Practice,
                stage,
                pair: None,
            });
        }
    }

    /// The answer of a recall was shown: what comes next is practice. Counts the miss and asks
    /// the item again at the end.
    fn reveal_miss(&mut self, item: &DrillItem) {
        self.revealed = true;
        self.tries = 0;
        self.missed.push(item.key.clone());
        self.ask_again_later(&item.key);
    }

    /// Add a retry of the item `key` at the end of the drill, once.
    fn ask_again_later(&mut self, key: &str) {
        let Some(at) = self.items.iter().position(|i| i.key == key) else {
            return;
        };
        if !self.steps.contains(&(at, Stage::Retry)) {
            self.steps.push((at, Stage::Retry));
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
                if self.recalling() {
                    self.say(self.prompt(), None, None)
                } else {
                    self.say(format!("Slowly: 「{slow}」. Now you."), None, None)
                }
            }
            Command::Skip => {
                self.last_miss = None;
                self.missed.retain(|k| *k != item.key);
                self.advance("Okay, skipping that one.".to_owned(), None)
            }
            Command::DontKnow if self.recalling() => {
                // A retry was recorded already: only the first recall counts.
                self.last_miss = None;
                let record = (self.stage() == Stage::Recall).then(|| (item.key.clone(), false));
                self.revealed = true;
                self.tries = 0;
                if record.is_some() {
                    self.missed.push(item.key.clone());
                    self.ask_again_later(&item.key);
                }
                let step = self.say(
                    format!("It's 「{}」. Say it.", self.said(&item)),
                    None,
                    record,
                );
                Step {
                    card: self.reveal_card(),
                    ..step
                }
            }
            Command::DontKnow => self.say(
                format!("Just copy me: 「{}」.", self.said(&item)),
                None,
                None,
            ),
            Command::SaidRight => self.dispute(),
        }
    }

    /// The learner says the last miss was right ("I said it right"): count it as right. A miss
    /// that was recorded is taken back (`retract`) and the right result saved instead; the drill
    /// moves on when the item is still the current one.
    fn dispute(&mut self) -> Step {
        let pair = self
            .last_miss
            .as_ref()
            .and_then(|m| m.pair.as_ref())
            .map(|(pair, _)| pair.clone());
        let mut step = self.dispute_miss();
        // Tuning is loosened once per pair and for three pairs at most in a drill.
        if let Some(pair) = pair
            && !self.loosened.contains(&pair)
            && self.loosened.len() < MAX_LOOSENED
        {
            self.loosened.push(pair.clone());
            step.loosen = Some(pair);
        }
        step
    }

    /// Take the last miss back (see [`Drill::dispute`]).
    fn dispute_miss(&mut self) -> Step {
        let Some(miss) = self.last_miss.take() else {
            let line = format!("I have nothing to take back. {}", self.prompt());
            return self.say(line, None, None);
        };
        let Some(at) = self.items.iter().position(|i| i.key == miss.key) else {
            return self.say(self.prompt(), None, None);
        };
        let item = self.items[at].clone();
        let over = self.at >= self.steps.len();
        let on_it = !over && self.step().0 == at;
        // A practice miss belongs to its own step: the same item at a later step is not it.
        let on_step = on_it && self.stage() == miss.stage;
        match miss.kind {
            MissKind::Practice if on_step => self.pass(&item, true),
            MissKind::Pending if on_step => self.pass(&item, false),
            MissKind::Practice | MissKind::Pending => self.say("Okay.".to_owned(), None, None),
            MissKind::Recorded => {
                self.missed.retain(|k| *k != item.key);
                if !self.right_keys.contains(&item.key) {
                    self.right += 1;
                    self.right_keys.push(item.key.clone());
                }
                // Its retry is no longer needed.
                let from = self.at.saturating_add(1);
                let mut index = 0;
                self.steps.retain(|s| {
                    index += 1;
                    index <= from || *s != (at, Stage::Retry)
                });
                let record = Some((item.key.clone(), true));
                let mut step = if on_it {
                    self.advance("Okay, counted as right.".to_owned(), record)
                } else if over {
                    Step {
                        speech: format!(
                            "Okay, counted as right. That makes {} of {} right.",
                            self.right,
                            self.items.len()
                        ),
                        card: self.summary_card(),
                        ..self.say(String::new(), None, record)
                    }
                } else {
                    let line = format!("Okay, counted as right. {}", self.prompt());
                    self.say(line, None, record)
                };
                step.retract = true;
                step
            }
        }
    }

    /// Move to the next step (or the end), leading with `lead`.
    fn advance(&mut self, lead: String, record: Option<(String, bool)>) -> Step {
        self.tries = 0;
        self.revealed = false;
        self.unrelated_run = 0;
        self.unsure_run = 0;
        self.rule_repeats = 0;
        self.grey_used = false;
        let prev = self.stage();
        self.at += 1;
        if self.at < self.steps.len() {
            // Another item: a miss before it can no longer be taken back.
            if self
                .last_miss
                .as_ref()
                .is_some_and(|m| m.key != self.items[self.steps[self.at].0].key)
            {
                self.last_miss = None;
            }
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
            // The next set is only offered after a good one.
            Some(_) if !self.passed() => end.push_str(
                " Let's go over this set once more before moving on. Say \"again\" to practise it.",
            ),
            // The day's new kana are used up: say what is possible, not a set that is refused.
            Some(_) if self.limit_reached => end.push_str(
                " That's all the new kana for today. Say \"again\" to practise this set once more, or we can stop here.",
            ),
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
            loosen: None,
            retract: false,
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
            Stage::Repeat if prev == Stage::Recall => format!(
                "Next few. Repeat after me: 「{}」.",
                self.said(self.current())
            ),
            Stage::Repeat => format!("Next: 「{}」.", self.said(self.current())),
            Stage::Retry if prev != Stage::Retry => {
                format!("Once more for the ones you missed. {}", self.prompt())
            }
            Stage::Retry => self.prompt(),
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
            loosen: None,
            retract: false,
        }
    }

    /// The card for the current item; `map` is the mora map of a miss.
    fn card(&self, map: Option<Vec<Segment>>) -> Card {
        if self.kind == Kind::Kana {
            return self.kana_card();
        }
        let item = self.current();
        let stage = self.stage();
        let recall = self.recalling();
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
        // A few words at a time: repeat them, then recall them.
        let order: Vec<usize> = all.collect();
        let steps = order
            .chunks(WORD_GROUP)
            .flat_map(|group| {
                let repeat = group.iter().map(|&i| (i, Stage::Repeat));
                repeat.chain(group.iter().map(|&i| (i, Stage::Recall)))
            })
            .collect();
        return Planned {
            steps,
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

/// `text` (hiragana, as the scorer writes it) in the script of `item`: katakana for an item
/// written in katakana, so a katakana drill never shows the hiragana twin of what it teaches.
fn in_script(item: &DrillItem, text: &str) -> String {
    match item.key.chars().next() {
        Some(c) if romaji::is_katakana(c) => romaji::katakana(text),
        _ => text.to_owned(),
    }
}

/// The kana of mora `index` of the item, in its own script.
fn item_mora(item: &DrillItem, index: usize) -> String {
    in_script(item, &mora_text(&item.kana, index))
}

/// What to tell the learner about a wrong sound or length on mora `mora`, with a `tip` on how to
/// make the sound when there is one. `spoken` is the word as the voice says it.
fn sound_hint(
    item: &DrillItem,
    spoken: &str,
    mora: usize,
    fault: &Fault,
    tip: Option<&str>,
) -> String {
    let said = item_mora(item, mora);
    let fault = match fault {
        Fault::Sound(heard) => Fault::Sound(in_script(item, heard)),
        Fault::Split(heard) => Fault::Split(in_script(item, heard)),
        other => other.clone(),
    };
    let tip = tip.map_or_else(String::new, |t| format!(" Tip: {t}"));
    format!(
        "Close: {}.{tip} Again: 「{spoken}」.",
        fault.describe(&said)
    )
}

/// The hint after the first miss of a word recall: its first sound. A one-sound word would be given
/// away by that, so it gets the first letter of its romaji instead ("It starts with M").
fn word_hint(item: &DrillItem) -> String {
    let chars = ctc::to_hiragana(&item.kana);
    if ctc::moras(&chars).len() > 1 {
        return format!("It starts with 「{}」.", item_mora(item, 0));
    }
    match item.romaji.chars().next() {
        Some(c) if !"aiueo".contains(c) => {
            format!("It starts with the letter {}.", c.to_ascii_uppercase())
        }
        _ => "It's only a vowel sound.".to_owned(),
    }
}

/// How the word's pitch goes, in a few words: `「はし」 goes high, then low`.
fn pitch_hint(item: &DrillItem, spoken: &str) -> String {
    let word = format!("「{spoken}」");
    let Some(tones) = &item.tones else {
        return format!("{word}.");
    };
    if tones.first() == Some(&true) {
        return format!("{word} goes high, then low.");
    }
    match tones.iter().rposition(|&high| high) {
        Some(last) if last + 1 < tones.len() => format!(
            "{word} rises, then drops after 「{}」.",
            item_mora(item, last)
        ),
        _ => format!("{word} starts low and rises."),
    }
}

/// The reading with the moras in `marks` in the `mark` tone and the rest in green.
fn mora_map(item: &DrillItem, marks: &[usize], mark: Tone) -> Vec<Segment> {
    let chars = ctc::to_hiragana(&item.kana);
    ctc::moras(&chars)
        .iter()
        .enumerate()
        .map(|(i, &(a, b))| {
            let tone = if marks.contains(&i) { mark } else { Tone::Good };
            plain(
                &in_script(item, &chars[a..b].iter().collect::<String>()),
                tone,
            )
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
        assert!(!step.finished, "the missed one is asked once more first");
        assert!(step.speech.contains("Let's move on"), "{}", step.speech);
        assert!(
            step.speech
                .contains("Once more for the ones you missed. Read the one on the screen."),
            "{}",
            step.speech
        );
        assert_eq!(drill.stage(), Stage::Retry);
        // The retry is practice: a right answer records nothing and the miss stands.
        let step = drill.attempt(Some(&said("あ", "あ")), &normal());
        assert_eq!(step.record, None);
        assert!(step.finished);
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
                    Stage::Retry => "T",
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
        assert!(!step.finished, "the word comes back once more");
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
        assert!(note.ends_with("never score attempts yourself."), "{note}");
        assert!(
            !note.contains("stop_drill"),
            "the rules say that, not the note"
        );
        assert!(note.len() < 450, "{note}");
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
            pitch_hint(&item("はし", &[true, false]), "はし"),
            "「はし」 goes high, then low."
        );
        assert_eq!(
            pitch_hint(&item("はし", &[false, true]), "はし"),
            "「はし」 starts low and rises."
        );
        assert_eq!(
            pitch_hint(&item("にほん", &[false, true, false]), "にほん"),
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
        drill.attempt(Some(&said("ご", "ご")), &normal());
        // The one that was shown comes back at the end.
        let step = drill.attempt(Some(&said("ぎ", "ぎ")), &normal());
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
        let make = |kana: &str| {
            Drill::new(Kind::Kana, pack_items(kana, true), None)
                .unwrap()
                .planned(Some("k".into()), Vec::new())
                .then(Some("the S row".into()))
        };
        // One of four skipped, the rest right (3 in 4): the rest of the row is offered.
        let mut drill = make("かきくけ");
        for kana in ["か", "き", "く", "く", "き"] {
            drill.attempt(Some(&said(kana, kana)), &normal());
        }
        drill.command(Command::Skip);
        drill.attempt(Some(&said("け", "け")), &normal());
        let step = drill.attempt(Some(&said("け", "け")), &normal());
        assert!(
            step.finished && step.speech.contains("Next: the rest of this row. Say"),
            "{}",
            step.speech
        );
        // Everything skipped is not a pass: the set is practised once more, no next offered.
        let mut drill = make("かき");
        let mut step = drill.command(Command::Skip);
        while !step.finished {
            step = drill.command(Command::Skip);
        }
        assert!(!drill.passed());
        assert!(!step.speech.contains("Next:"), "{}", step.speech);
        assert!(
            step.speech.ends_with("Say \"again\" to practise it."),
            "{}",
            step.speech
        );
        // Nothing skipped: the named row stands.
        let mut drill = make("かき");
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

    /// Word items (text and kana the same) for the tests of the word drill.
    fn words(list: &[&str]) -> Vec<DrillItem> {
        list.iter()
            .map(|w| DrillItem {
                key: (*w).into(),
                text: (*w).into(),
                kana: (*w).into(),
                romaji: romaji::to_romaji(w),
                meaning: Some(format!("meaning of {w}")),
                hint: None,
                fresh: false,
                tones: None,
            })
            .collect()
    }

    #[test]
    fn words_are_taken_three_at_a_time_repeated_then_recalled() {
        let list = ["ほん", "みず", "いぬ", "ねこ", "とり", "はな", "つき"];
        let mut drill = Drill::new(Kind::Word, words(&list), None).unwrap();
        let queue: Vec<&str> = drill
            .steps
            .iter()
            .map(|&(i, stage)| match stage {
                Stage::Repeat => ["ほん", "みず", "いぬ", "ねこ", "とり", "はな", "つき"][i],
                _ => ["r1", "r2", "r3", "r4", "r5", "r6", "r7"][i],
            })
            .collect();
        assert_eq!(
            queue,
            [
                "ほん", "みず", "いぬ", "r1", "r2", "r3", "ねこ", "とり", "はな", "r4", "r5", "r6",
                "つき", "r7"
            ]
        );
        // Repeat the first three, recall them, then a new group starts.
        let mut step = drill.attempt(Some(&said("ほん", "ほん")), &normal());
        assert!(step.speech.contains("Next: 「みず」."), "{}", step.speech);
        for word in ["みず", "いぬ"] {
            step = drill.attempt(Some(&said(word, word)), &normal());
        }
        assert!(
            step.speech.contains("Now without my help"),
            "{}",
            step.speech
        );
        for word in ["ほん", "みず", "いぬ"] {
            step = drill.attempt(Some(&said(word, word)), &normal());
        }
        assert!(
            step.speech.contains("Next few. Repeat after me: 「ねこ」."),
            "{}",
            step.speech
        );
        assert_eq!(drill.right, 3);
    }

    /// A word drill with one word, past the repeat, at the recall.
    fn recalling_one_word() -> Drill {
        let mut drill = Drill::new(Kind::Word, words(&["ほん"]), None).unwrap();
        drill.attempt(Some(&said("ほん", "ほん")), &normal());
        assert_eq!(drill.stage(), Stage::Recall);
        drill
    }

    #[test]
    fn a_word_recall_is_helped_with_its_first_sound_then_shown_then_practised() {
        let mut drill = recalling_one_word();
        // First miss: the first sound, nothing recorded, the answer still hidden.
        let step = drill.attempt(Some(&said("ぼん", "ほん")), &normal());
        assert_eq!(step.speech, "Not quite. It starts with 「ほ」. Try again.");
        assert_eq!(step.record, None);
        assert!(drill.answer_hidden());
        // Second miss: the answer is shown and the miss is recorded.
        let step = drill.attempt(Some(&said("ぼん", "ほん")), &normal());
        assert_eq!(step.speech, "Not quite. It's 「ほん」. Say it.");
        assert_eq!(step.record, Some(("ほん".into(), false)));
        assert!(!drill.answer_hidden());
        // One practice repeat: right, and nothing more is recorded; the word comes back once.
        let step = drill.attempt(Some(&said("ほん", "ほん")), &normal());
        assert_eq!(step.record, None);
        assert!(!step.finished);
        assert!(
            step.speech
                .contains("Once more for the ones you missed. How do you say"),
            "{}",
            step.speech
        );
        let step = drill.attempt(Some(&said("ほん", "ほん")), &normal());
        assert_eq!(step.record, None);
        assert!(step.finished);
        assert!(step.speech.contains("0 of 1 right"), "{}", step.speech);
    }

    #[test]
    fn a_missed_recall_is_asked_once_more_at_the_end_and_not_recorded_again() {
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", false), None).unwrap();
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(step.record, Some(("あ".into(), false)));
        assert_eq!(queue(&drill), ["あR", "いR", "あT"]);
        // The practice repeat after the reveal, then the next one.
        drill.attempt(Some(&said("あ", "あ")), &normal());
        let step = drill.attempt(Some(&said("い", "い")), &normal());
        assert_eq!(step.record, Some(("い".into(), true)));
        assert_eq!(drill.stage(), Stage::Retry);
        assert!(step.speech.contains("Once more for the ones you missed."));
        // Missing the retry does not schedule another one, or record anything.
        drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(drill.steps.len(), 3);
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(step.record, None);
        assert!(step.finished, "{}", step.speech);
        assert!(step.speech.contains("1 of 2 right"), "{}", step.speech);
        // "I don't know" at a recall also brings the item back; a retry's does not.
        let mut drill = Drill::new(Kind::Kana, pack_items("あ", false), None).unwrap();
        drill.command(Command::DontKnow);
        assert_eq!(queue(&drill), ["あR", "あT"]);
        drill.attempt(Some(&said("あ", "あ")), &normal());
        let step = drill.command(Command::DontKnow);
        assert_eq!(step.record, None, "already recorded once");
        assert_eq!(drill.steps.len(), 2);
    }

    #[test]
    fn the_second_miss_of_an_item_says_how_to_make_the_sound() {
        let mut drill = Drill::new(Kind::Kana, pack_items("が", false), None).unwrap();
        // First miss: the answer is shown, no tip yet.
        let step = drill.attempt(Some(&said("あ", "が")), &normal());
        assert_eq!(step.speech, "Not quite. It's 「が」. Say it.");
        // Second miss: what was heard, how to fix it, then the item again.
        let step = drill.attempt(Some(&said("あ", "が")), &normal());
        assert_eq!(
            step.speech,
            "Close: that sounded like 「あ」, not 「が」. Tip: Start with a soft G at the back \
             of your throat, like the g in \"go\". Again: 「が」."
        );
        // The third miss moves on; no tip is repeated.
        let step = drill.attempt(Some(&said("あ", "が")), &normal());
        assert!(!step.speech.contains("Tip:"), "{}", step.speech);
        // A tip also rides on a word's reveal (the second miss) and on a move-on.
        let mut drill = Drill::new(Kind::Word, words(&["がく"]), None).unwrap();
        drill.attempt(Some(&said("がく", "がく")), &normal());
        let step = drill.attempt(Some(&said("あく", "がく")), &normal());
        assert!(step.speech.starts_with("Not quite. It starts with 「が」."));
        assert!(!step.speech.contains("Tip:"), "{}", step.speech);
        let step = drill.attempt(Some(&said("あく", "がく")), &normal());
        assert!(
            step.speech
                .starts_with("Not quite. It's 「がく」. Say it. Tip:"),
            "{}",
            step.speech
        );
    }

    /// A check that said `spoken` right but where a wrong sound nearly won by `gain`.
    fn near(spoken: &str, target: &str, gain: f64) -> Check {
        let mut check = said(spoken, target);
        check.moras[0] = (gain, Some(Fault::Sound("い".into())));
        check
    }

    #[test]
    fn a_result_too_close_to_call_is_asked_again_once_and_not_recorded() {
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", false), None).unwrap();
        // Margin 5: a wrong sound that nearly won (4) is unclear; 2 is plainly fine.
        let step = drill.attempt(Some(&near("あ", "あ", 4.0)), &normal());
        assert_eq!(step.speech, "I'm not sure. I heard 「あ」. Once more?");
        assert_eq!(step.record, None);
        assert!(!step.finished);
        assert_eq!(drill.current().key, "あ");
        assert_eq!(drill.tries, 0);
        assert_eq!(drill.right, 0);
        // Once more, still unclear: it is not asked a second time; the attempt counts.
        let step = drill.attempt(Some(&near("あ", "あ", 4.0)), &normal());
        assert_eq!(step.record, Some(("あ".into(), true)));
        // The next item gets its own one chance; below the band it is simply right.
        let step = drill.attempt(Some(&near("い", "い", 2.0)), &normal());
        assert_eq!(step.record, Some(("い".into(), true)));
        // Above the margin it is a miss, as before.
        let mut drill = Drill::new(Kind::Kana, pack_items("あ", false), None).unwrap();
        let step = drill.attempt(Some(&near("あ", "あ", 6.0)), &normal());
        assert!(step.speech.starts_with("Not quite"), "{}", step.speech);
    }

    #[test]
    fn i_said_it_right_takes_a_recorded_miss_back_and_counts_it() {
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", false), None).unwrap();
        assert!(!drill.disputable());
        let step = drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(step.record, Some(("あ".into(), false)));
        assert!(drill.disputable());
        assert_eq!(queue(&drill), ["あR", "いR", "あT"]);
        let step = drill.command(Command::SaidRight);
        assert_eq!(step.record, Some(("あ".into(), true)));
        assert!(step.retract);
        assert!(
            step.speech.starts_with("Okay, counted as right."),
            "{}",
            step.speech
        );
        assert!(
            step.speech.ends_with("Read the one on the screen."),
            "{}",
            step.speech
        );
        assert_eq!(drill.current().key, "い");
        assert_eq!(queue(&drill), ["あR", "いR"], "no retry for it any more");
        assert_eq!((drill.right, drill.missed.len()), (1, 0));
        assert!(!drill.disputable());
        // Nothing left to take back.
        let step = drill.command(Command::SaidRight);
        assert_eq!(step.record, None);
        let step = drill.attempt(Some(&said("い", "い")), &normal());
        assert!(step.finished);
        assert!(step.speech.contains("2 of 2 right"), "{}", step.speech);
    }

    #[test]
    fn i_said_it_right_after_a_hint_counts_the_attempt_or_the_practice() {
        // A word's first miss is only a hint: saying it was right records a right result.
        let mut drill = recalling_one_word();
        drill.attempt(Some(&said("ぼん", "ほん")), &normal());
        let step = drill.command(Command::SaidRight);
        assert_eq!(step.record, Some(("ほん".into(), true)));
        assert!(!step.retract);
        assert!(step.finished);
        assert!(step.speech.contains("1 of 1 right"), "{}", step.speech);
        // A practice miss records nothing; the practice counts as done.
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", true), None).unwrap();
        drill.attempt(Some(&said("え", "あ")), &normal());
        assert!(drill.disputable());
        let step = drill.command(Command::SaidRight);
        assert_eq!(step.record, None);
        assert!(!step.retract);
        assert_eq!(drill.current().key, "い");
    }

    #[test]
    fn i_said_it_right_still_works_after_the_miss_moved_on_even_at_the_end() {
        let mut drill = Drill::new(Kind::Kana, pack_items("あ", false), None).unwrap();
        drill.attempt(Some(&said("え", "あ")), &normal());
        // Two practice misses move on to the retry, two more end the drill.
        for _ in 0..4 {
            drill.attempt(Some(&said("え", "あ")), &normal());
        }
        assert_eq!(drill.at, drill.steps.len(), "the drill is over");
        let step = drill.command(Command::SaidRight);
        assert_eq!(step.record, Some(("あ".into(), true)));
        assert!(step.retract);
        assert!(
            step.speech
                .contains("counted as right. That makes 1 of 1 right."),
            "{}",
            step.speech
        );
        assert!(!step.finished);
    }

    #[test]
    fn the_next_set_is_offered_only_after_three_in_four_were_right() {
        let make = || {
            Drill::new(Kind::Kana, pack_items("かきくけこ", false), None)
                .unwrap()
                .planned(Some("k".into()), Vec::new())
                .then(Some("the S row".into()))
        };
        // 2 of 5 right (two skipped, one said wrong twice): not passed.
        let mut drill = make();
        drill.attempt(Some(&said("か", "か")), &normal());
        drill.attempt(Some(&said("き", "き")), &normal());
        drill.command(Command::Skip);
        drill.command(Command::Skip);
        let mut step = drill.command(Command::Skip);
        while !step.finished {
            step = drill.command(Command::Skip);
        }
        assert!(!drill.passed());
        assert!(!step.speech.contains("Next:"), "{}", step.speech);
        assert!(
            step.speech
                .contains("go over this set once more before moving on"),
            "{}",
            step.speech
        );
        // 4 of 5 right: passed, and the next row is offered.
        let mut drill = make();
        for kana in ["か", "き", "く", "け"] {
            drill.attempt(Some(&said(kana, kana)), &normal());
        }
        let step = drill.command(Command::Skip);
        assert!(drill.passed());
        assert!(step.speech.contains("Next: the S row."), "{}", step.speech);
    }

    #[test]
    fn a_word_the_voice_would_misread_is_said_with_the_scored_kana() {
        let item = DrillItem {
            key: "日本".into(),
            text: "日本".into(),
            kana: "にほん".into(),
            romaji: "nihon".into(),
            meaning: Some("Japan".into()),
            hint: None,
            fresh: false,
            tones: None,
        };
        let mut other = words(&["ほん"]);
        let mut items = vec![item];
        items.append(&mut other);
        let drill = Drill::new(Kind::Word, items, None)
            .unwrap()
            .speaking(vec![("日本".into(), "にほん".into())]);
        let (opening, card) = drill.opening();
        assert!(
            opening.ends_with("Repeat after me: 「にほん」."),
            "{opening}"
        );
        // The card still shows the word, with its reading above.
        assert_eq!(card.rows[0][0].text, "日本");
        assert_eq!(card.rows[0][0].ruby.as_deref(), Some("にほん"));
        // The note names what is said, so the model says the same.
        assert!(
            drill.note().contains("「にほん」, repeat after me"),
            "{}",
            drill.note()
        );
        assert!(drill.note().contains("Say 「にほん」."));
        // The word that needs no change is said as written.
        assert_eq!(drill.said(&drill.items[1]), "ほん");
    }

    #[test]
    fn the_note_tells_the_model_not_to_score() {
        let drill = Drill::new(Kind::Kana, kana_items(), None).unwrap();
        assert!(drill.note().contains("never score attempts yourself"));
    }

    #[test]
    fn a_drill_saved_before_these_fields_existed_still_loads() {
        let drill = Drill::new(Kind::Kana, pack_items("あい", false), None).unwrap();
        let mut json = serde_json::to_value(&drill).unwrap();
        let fields = json.as_object_mut().unwrap();
        for key in ["miss_counts", "grey_used", "last_miss", "spoken"] {
            assert!(fields.remove(key).is_some(), "{key}");
        }
        let back: Drill = serde_json::from_value(json).unwrap();
        assert_eq!(back.current().key, "あ");
        assert!(!back.disputable());
        // A saved drill with a retry step round-trips.
        let mut drill = drill;
        drill.attempt(Some(&said("え", "あ")), &normal());
        let text = serde_json::to_string(&drill).unwrap();
        let back: Drill = serde_json::from_str(&text).unwrap();
        assert_eq!(queue(&back), ["あR", "いR", "あT"]);
        assert!(back.disputable());
    }

    #[test]
    fn a_miss_cannot_be_taken_back_once_the_drill_is_on_another_item() {
        // The first item was shown and then moved on from; the next one is not credited for it.
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", false), None).unwrap();
        drill.attempt(Some(&said("え", "あ")), &normal());
        drill.attempt(Some(&said("え", "あ")), &normal());
        drill.attempt(Some(&said("え", "あ")), &normal());
        assert_eq!(drill.current().key, "い");
        assert!(!drill.disputable());
        let step = drill.command(Command::SaidRight);
        assert_eq!(step.record, None);
        assert!(
            step.speech.starts_with("I have nothing to take back."),
            "{}",
            step.speech
        );
        assert_eq!(drill.current().key, "い");
        // Nor after a pass of the next one, nor after a fresh start of the half-done try.
        let mut drill = Drill::new(Kind::Kana, pack_items("あい", false), None).unwrap();
        drill.attempt(Some(&said("え", "あ")), &normal());
        assert!(drill.disputable());
        drill.rewind();
        assert!(!drill.disputable());
    }

    #[test]
    fn i_dont_know_after_a_hint_leaves_nothing_to_take_back() {
        let mut drill = recalling_one_word();
        drill.attempt(Some(&said("ぼん", "ほん")), &normal());
        let step = drill.command(Command::DontKnow);
        assert_eq!(step.record, Some(("ほん".into(), false)));
        assert!(!drill.disputable(), "no wrong and right both recorded");
        let step = drill.command(Command::SaidRight);
        assert_eq!(step.record, None);
    }

    #[test]
    fn a_practice_miss_is_taken_back_at_its_own_step_not_at_the_next_one() {
        // Missed twice while repeating after Emily: on to the recall of the same word.
        let mut drill = Drill::new(Kind::Word, words(&["ほん"]), None).unwrap();
        drill.attempt(Some(&said("ぼん", "ほん")), &normal());
        drill.attempt(Some(&said("ぼん", "ほん")), &normal());
        assert_eq!(drill.stage(), Stage::Recall);
        let step = drill.command(Command::SaidRight);
        assert_eq!(step.record, None);
        assert!(!step.finished);
        assert_eq!(drill.stage(), Stage::Recall, "the recall is not skipped");
    }

    #[test]
    fn a_one_sound_word_is_not_given_away_by_its_hint_and_a_recall_does_not_name_it() {
        let item = |text: &str, romaji: &str| DrillItem {
            romaji: romaji.into(),
            ..words(&[text]).remove(0)
        };
        assert_eq!(word_hint(&item("めし", "meshi")), "It starts with 「め」.");
        assert_eq!(word_hint(&item("め", "me")), "It starts with the letter M.");
        assert_eq!(word_hint(&item("い", "i")), "It's only a vowel sound.");
        // In recall, audio that is no attempt does not say what the answer is.
        let mut drill = Drill::new(Kind::Word, words(&["ほん"]), None).unwrap();
        drill.attempt(Some(&said("ほん", "ほん")), &normal());
        let step = drill.attempt(Some(&stray("ほん")), &normal());
        assert!(
            step.speech.starts_with("That didn't sound like an answer."),
            "{}",
            step.speech
        );
        assert!(!step.speech.contains("「ほん」"), "{}", step.speech);
    }

    #[test]
    fn the_tip_comes_with_a_hint_that_is_followed_by_another_try() {
        // Meeting り: missed twice (no retry after the second, so no tip there) ...
        let mut drill = Drill::new(Kind::Kana, pack_items("り", true), None).unwrap();
        let step = drill.attempt(Some(&said("い", "り")), &normal());
        assert!(!step.speech.contains("Tip:"), "{}", step.speech);
        let step = drill.attempt(Some(&said("い", "り")), &normal());
        assert!(step.speech.starts_with("Let's move on"), "{}", step.speech);
        assert!(!step.speech.contains("Tip:"), "{}", step.speech);
        // ... so it is said at the first miss of the recall, when the answer is shown.
        assert_eq!(drill.stage(), Stage::Recall);
        let step = drill.attempt(Some(&said("い", "り")), &normal());
        assert!(
            step.speech
                .starts_with("Not quite. It's 「り」. Say it. Tip: Touch the tip of your tongue"),
            "{}",
            step.speech
        );
        // Said once only.
        let step = drill.attempt(Some(&said("い", "り")), &normal());
        assert!(!step.speech.contains("Tip:"), "{}", step.speech);
    }

    #[test]
    fn a_set_that_used_up_the_days_new_kana_does_not_offer_a_next_one() {
        let make = |limited: bool| {
            Drill::new(Kind::Kana, pack_items("か", false), None)
                .unwrap()
                .planned(Some("k".into()), Vec::new())
                .then(Some("the S row".into()))
                .limited(limited)
        };
        let step = make(true).attempt(Some(&said("か", "か")), &normal());
        assert!(!step.speech.contains("Next:"), "{}", step.speech);
        assert!(
            step.speech
                .contains("all the new kana for today. Say \"again\""),
            "{}",
            step.speech
        );
        let step = make(false).attempt(Some(&said("か", "か")), &normal());
        assert!(step.speech.contains("Next: the S row."), "{}", step.speech);
    }

    #[test]
    fn a_katakana_miss_names_the_katakana_it_sounded_like_and_logs_it_as_katakana() {
        // Met first, so the miss is practice: a hint, no answer given away.
        let mut drill = Drill::new(Kind::Kana, pack_items("ツ", true), None).unwrap();
        let step = drill.attempt(Some(&said("し", "ツ")), &normal());
        assert_eq!(step.confusion, Some(("ツ".to_owned(), "シ".to_owned())));
        assert!(
            step.speech.contains("that sounded like 「シ」, not 「ツ」"),
            "{}",
            step.speech
        );
        assert!(
            drill
                .attempt(Some(&said("つ", "ツ")), &normal())
                .confusion
                .is_none()
        );
    }

    #[test]
    fn marked_katakana_are_met_with_their_katakana_rule_and_pair() {
        let mut drill = Drill::new(Kind::Kana, pack_items("ガギ", true), None).unwrap();
        assert_eq!(drill.stage(), Stage::Rule);
        assert_eq!(
            drill.prompt(),
            "Two small marks at the top right make a softer, buzzing sound. 「カ」 becomes 「ガ」. Say okay to go on."
        );
        assert_eq!(
            drill.card(None).rows[0][0].text,
            "カキクケコ \u{2192} ガギグゲゴ"
        );
        let step = drill.hear_rule(true);
        assert!(
            step.speech
                .contains("「カ」 with the marks is 「ガ」. Say 「ガ」."),
            "{}",
            step.speech
        );
        let glyphs: Vec<(&str, Option<&str>)> = step
            .card
            .hero
            .iter()
            .map(|g| (g.text.as_str(), g.caption.as_deref()))
            .collect();
        assert_eq!(glyphs, [("カ", Some("ka")), ("ガ", Some("ga"))]);
    }

    #[test]
    fn a_katakana_look_alike_gets_its_side_by_side_step() {
        let wanted = vec![("ツ".to_owned(), partner("シ"))];
        let mut drill = Drill::new(Kind::Kana, pack_items("アツ", false), None)
            .unwrap()
            .planned(None, wanted);
        assert_eq!(queue(&drill), ["アR", "ツR", "ツC"]);
        drill.attempt(Some(&said("あ", "ア")), &normal());
        let step = drill.attempt(Some(&said("つ", "ツ")), &normal());
        assert!(
            step.speech
                .ends_with("A quick comparison. This is 「シ」, this is 「ツ」. Say 「ツ」."),
            "{}",
            step.speech
        );
        let shown: Vec<&str> = step.card.hero.iter().map(|g| g.text.as_str()).collect();
        assert_eq!(shown, ["シ", "ツ"]);
        let step = drill.attempt(Some(&said("つ", "ツ")), &normal());
        assert_eq!(step.settled, Some(("ツ".to_owned(), "シ".to_owned())));
    }

    #[test]
    fn every_katakana_hint_fits_two_lines() {
        for kana in crate::content::pack().katakana() {
            let hint = crate::hints::shape(&kana.char);
            assert!(
                hint.as_ref().is_some_and(|h| h.chars().count() <= 70)
                    || kana.char.chars().count() > 1,
                "{}: {hint:?}",
                kana.char
            );
        }
    }

    /// A dispute of one pair loosens the tuning once, three pairs at most in a drill.
    #[test]
    fn disputes_loosen_one_pair_once_and_three_pairs_at_most_per_drill() {
        let mut drill = Drill::new(Kind::Kana, pack_items("かきくけ", true), None).unwrap();
        let mut loosened = Vec::new();
        // Each meeting is said as あ: a wrong sound on a one-mora kana, disputed at once.
        for _ in 0..3 {
            drill.attempt(Some(&said("あ", &drill.current().kana.clone())), &normal());
            loosened.push(drill.command(Command::SaidRight).loosen);
        }
        assert_eq!(
            loosened,
            [
                Some("か>あ".to_owned()),
                Some("き>あ".to_owned()),
                Some("く>あ".to_owned())
            ]
        );
        // Recall of く, said as え: a fourth pair is over the limit of three.
        assert_eq!(drill.stage(), Stage::Recall);
        drill.attempt(Some(&said("え", "く")), &normal());
        assert_eq!(drill.command(Command::SaidRight).loosen, None);
        // The same pair again (き said as あ at its recall) is not loosened twice either.
        drill.attempt(Some(&said("あ", "き")), &normal());
        assert_eq!(drill.command(Command::SaidRight).loosen, None);
        assert!(!drill.struggling() || drill.loosened.len() >= 2);
        // A wrong length or pitch has no pair to loosen.
        let mut word = Drill::new(Kind::Kana, pack_items("かき", true), None).unwrap();
        word.attempt(Some(&said("か", "か")), &normal());
        assert_eq!(word.command(Command::SaidRight).loosen, None);
    }

    #[test]
    fn a_drill_that_goes_badly_is_struggling_and_old_misses_still_load() {
        let mut drill = Drill::new(Kind::Kana, pack_items("かき", true), None).unwrap();
        assert!(!drill.struggling());
        drill.loosened = vec!["か>あ".into(), "き>あ".into()];
        assert!(drill.struggling());
        drill.loosened.clear();
        drill.missed = vec!["あ".into(); 5];
        assert!(drill.struggling());
        // A miss saved before tuning existed has no pair, and a drill saved before it no list.
        let old: LastMiss =
            serde_json::from_str(r#"{"key":"か","kind":"Practice","stage":"Meet"}"#).unwrap();
        assert_eq!(old.pair, None);
        let mut value = serde_json::to_value(&drill).unwrap();
        value.as_object_mut().unwrap().remove("loosened");
        let back: Drill = serde_json::from_value(value).unwrap();
        assert!(back.loosened.is_empty());
    }

    #[test]
    fn only_a_meeting_a_recall_or_a_retry_of_one_kana_expects_a_short_answer() {
        let mut drill = Drill::new(Kind::Kana, pack_items("がぎ", true), None).unwrap();
        assert_eq!(drill.stage(), Stage::Rule);
        assert!(!drill.expects_short_answer());
        drill.acknowledge();
        assert_eq!(drill.stage(), Stage::Meet);
        assert!(drill.expects_short_answer());
        // A word is not a short answer, and neither is a long mark item.
        let word = Drill::new(Kind::Word, pack_items("あ", false), None).unwrap();
        assert!(!word.expects_short_answer());
        let long = Drill::new(Kind::Kana, pack_items("あ", true), None).unwrap();
        assert!(long.expects_short_answer());
        let mut two = pack_items("あ", true);
        two[0].kana = "あー".into();
        assert!(
            !Drill::new(Kind::Kana, two, None)
                .unwrap()
                .expects_short_answer()
        );
    }

    #[test]
    fn the_fixed_lines_are_whole_sentences_without_kana_or_numbers() {
        let mut seen = std::collections::HashSet::new();
        for line in FIXED_LINES {
            assert!(seen.insert(*line), "{line} twice");
            assert!(line.ends_with(['.', '?', '!']), "{line}");
            assert!(
                !line.chars().any(|c| c.is_ascii_digit() || c > '\u{2fff}'),
                "{line}"
            );
        }
        for praise in PRAISE {
            assert!(FIXED_LINES.contains(&praise), "{praise}");
        }
    }

    #[test]
    fn a_one_mora_word_is_not_tuned_or_disputed_like_a_kana() {
        let mut word = pack_items("き", false);
        word[0].meaning = Some("tree".into());
        let mut drill = Drill::new(Kind::Word, word, None).unwrap();
        assert!(!drill.is_kana());
        drill.attempt(Some(&said("あ", "き")), &normal());
        assert_eq!(drill.command(Command::SaidRight).loosen, None);
        let kana = Drill::new(Kind::Kana, pack_items("き", true), None).unwrap();
        assert!(kana.is_kana());
    }

    #[test]
    fn a_drill_knows_its_script_from_its_set_or_its_kana() {
        use crate::rows::Script;
        let hira = Drill::new(Kind::Kana, pack_items("あい", true), None).unwrap();
        assert_eq!(hira.script(), Some(Script::Hiragana));
        let kata = Drill::new(Kind::Kana, pack_items("アイ", true), None).unwrap();
        assert_eq!(kata.script(), Some(Script::Katakana));
        let mixed = Drill::new(Kind::Kana, pack_items("あイ", false), None).unwrap();
        assert_eq!(mixed.script(), None);
        let named = Drill::new(Kind::Kana, pack_items("あ", true), None)
            .unwrap()
            .planned(Some("kata-k".into()), Vec::new());
        assert_eq!(named.script(), Some(Script::Katakana));
        let word = Drill::new(Kind::Word, pack_items("あ", false), None).unwrap();
        assert_eq!(word.script(), None);
    }
}
