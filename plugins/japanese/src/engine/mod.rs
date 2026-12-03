//! A drill that runs by itself, without the language model: Emily says an item, listens, grades
//! the attempt with the scorer and moves on. A drill is a queue of steps, each one item at one
//! stage:
//!
//! - **Meet**: the first meeting of a new kana. Emily says it and shows the shape hint; the
//!   learner repeats. Not recorded.
//! - **Repeat**: Emily says a word or a sentence and shows it; the learner repeats. Not recorded:
//!   copying a sound is not knowing it. A sentence that is repeated with a stop in the middle is
//!   asked once more in one breath (see [`crate::score::fluency`]).
//! - **Note**: a teaching line, listened to and never graded: before the first pair of a dakuten
//!   or handakuten group, what the marks do (「か」 becomes 「が」); before the words of a kanji,
//!   what it means. Whatever the learner says (but "again", "slower" and "I don't know", which
//!   say it again) moves on.
//! - **Contrast**: two kana or two words that were mixed up before, side by side ("This is 「た」,
//!   this is 「だ」. Say 「だ」."). Graded against the second one like any practice step, not
//!   recorded.
//! - **Recall**: what the item's [`Kind`] asks: read it, say it from its meaning, tell what it
//!   means (also from hearing it with the card hidden), or fill the blank of a sentence. This is
//!   what the spaced review records.
//!
//! New words are taken in groups of three: each is repeated, then each is recalled, easiest kind
//! first. Items the learner has practised before are only recalled. New kana are met in groups of
//! at most three and recalled in reverse order of meeting. After a group, one contrast step is
//! added when the learner has often mixed one of its kana or words up with another (at most
//! [`MAX_CONTRASTS`] in a drill).
//!
//! - **Retry**: a recall that was missed is asked once more, without help, at the end of the drill.
//!   Practice only: the miss is already recorded.
//!
//! A miss gets one more try with a precise hint; a second miss moves on, and so does any miss of
//! an item already missed [`ITEM_MISS_LIMIT`] times in the drill. A recall whose kind has a
//! cue ladder is helped first (its first sound or letter), then shown. The second miss of an item
//! adds a short tip on how to make the sound (the first, on a pair the voice check found mixed).
//! A result that was only just short of a miss is not counted: the learner is asked
//! once more. The learner can say "again", "slower", "skip", "I don't know" or "I said it right"
//! at any time. Without a scorer the learner says whether they got each answer
//! ([`Drill::listening`]).

pub(crate) mod cards;
mod flow;
mod grade;
mod lines;
mod plan;
mod selfcheck;

use std::collections::BTreeMap;

use emily_plugin::Card;
use serde::{Deserialize, Serialize};

use crate::items::{Fill, Kind};
use crate::kana::rows;
use crate::profile::KnownKana;
use crate::romaji;
use crate::score::{Target, ctc};
use crate::srs::schedule::Grade;

pub use lines::FIXED_LINES;
use plan::plan;

/// One item of a drill.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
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
    /// New to the learner: met or repeated first, not just recalled.
    pub fresh: bool,
    /// What recalling it asks.
    #[serde(default)]
    pub kind: Kind,
    /// The accepted English answers, for an item the learner is asked the meaning of.
    #[serde(default)]
    pub answers: Vec<String>,
    /// The voice's other reading of the text: accepted when grading, never taught.
    #[serde(default)]
    pub alt: Option<String>,
    /// This is a kana of the table (it gets the big-glyph card and the kana planner's steps).
    /// Said of the item itself, not of its key: a word spelled like a kana is not one.
    #[serde(default)]
    pub table_kana: bool,
    /// A teaching line to listen to instead of something to answer.
    #[serde(default)]
    pub note: Option<Note>,
    /// The blank of a cloze: `text` is the sentence with its blank and `kana` reads the whole
    /// sentence, filled.
    #[serde(default)]
    pub blank: Option<Blank>,
}

/// What a cloze is missing, and how it reads once filled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Blank {
    /// The sentence with the blank filled, as written.
    pub filled: String,
    /// The word that fills it: saying only that is a right answer too.
    pub fill: Fill,
}

/// A teaching line (what a kanji means, what the marks of a dakuten group do): listened to, never
/// graded.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Note {
    /// What is said.
    pub spoken: String,
    /// The short line on the card.
    pub card: String,
}

impl DrillItem {
    /// Whether this is a kana of the table.
    pub fn is_kana(&self) -> bool {
        self.table_kana
    }

    /// Whether this is a teaching line, not something to answer.
    pub fn is_note(&self) -> bool {
        self.note.is_some()
    }

    /// The text as written once answered: a cloze with its blank filled.
    pub fn written(&self) -> &str {
        self.blank.as_ref().map_or(&self.text, |b| &b.filled)
    }

    /// The reading the learner is cued towards: the word of a cloze's blank, else the reading.
    pub fn cue_kana(&self) -> &str {
        self.blank.as_ref().map_or(&self.kana, |b| &b.fill.kana)
    }

    /// Every sound that is a right answer, to be scored in one run: the reading (with the pitch,
    /// if it is checked), then the word of a cloze's blank, then the voice's other reading. A
    /// cloze is answered with its word: the whole sentence is found out by its check, which is
    /// first (see [`Drill::attempt`]).
    pub fn targets(&self) -> Vec<Target<'_>> {
        let main = Target {
            kana: &self.kana,
            tones: self.tones.as_deref(),
        };
        let word = self.blank.as_ref().map(|b| Target {
            kana: &b.fill.kana,
            tones: None,
        });
        let alt = self.alt.as_deref().map(|kana| Target { kana, tones: None });
        [main].into_iter().chain(word).chain(alt).collect()
    }

    /// The accepted English answers: the listed ones, else the meaning.
    pub fn accepted(&self) -> Vec<String> {
        if self.answers.is_empty() {
            self.meaning.iter().cloned().collect()
        } else {
            self.answers.clone()
        }
    }
}

/// A kana set is passed, and the next one offered, when this share (3 in 4) of it was right.
const PASS_NUM: u32 = 3;
const PASS_DEN: u32 = 4;

/// An answer of this many moras or fewer is short: the pause that ends the turn can be short.
const SHORT_MORAS: usize = 2;

/// The most pairs "I said it right" may loosen the tuning of in one drill.
pub const MAX_LOOSENED: usize = 3;

/// An item missed this many times in one drill (across its steps) is not tried twice in a row
/// any more: a practice miss moves on at once. Recall is still graded and recorded, and the one
/// retry at the end of the drill stays, because a try after a break teaches the most.
pub const ITEM_MISS_LIMIT: u32 = 3;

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
    /// Hear a teaching line (what the marks of a dakuten group do, what a kanji means). Not graded.
    Note,
    /// Two kana or two words side by side that the learner mixes up; say the second.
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
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Step {
    /// Spoken (Japanese inside 「」).
    pub speech: String,
    /// Shown with the speech.
    pub card: Card,
    /// A recall result to save: the key and how it went. Right is `Hard` when it was not clean:
    /// it came after a cue, a second ask, or the learner's own word that it was right.
    pub record: Option<(String, Grade)>,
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
    /// A contrast on this pair (the text asked for, the text it is mixed up with) was passed:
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

/// A running drill.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Drill {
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
    /// Items whose reading could not be confirmed: practised, never recorded, and spoken from
    /// their kana (the voice may read the text another way).
    #[serde(default)]
    unverified: Vec<String>,
    /// The pairs the tuning was loosened for in this drill: one each, three at most.
    #[serde(default)]
    loosened: Vec<String>,
    /// Nothing can listen: the learner says whether they got each answer (see
    /// [`Drill::self_check`]).
    #[serde(default)]
    unscored: bool,
    /// The answer of this recall was shown and "Did you get it?" asked.
    #[serde(default)]
    reported: bool,
    /// An unscored drill already said that a repeat cannot be checked by ear.
    #[serde(default)]
    unchecked_told: bool,
    /// The pause of this repeat was already pointed out: it is only said once.
    #[serde(default)]
    pause_advised: bool,
    /// A word the learner was taught that the next attempt sounds like (see
    /// [`Drill::mixed_with`]).
    #[serde(default)]
    said_word: Option<String>,
}

impl Drill {
    /// A drill over `items` (at least one). `credit` is the voice credit for the card footer.
    pub fn new(items: Vec<DrillItem>, credit: Option<String>) -> Option<Self> {
        let steps = plan(&items, &[]).steps;
        (!items.is_empty()).then_some(Self {
            items,
            steps,
            footer: credit,
            ..Self::default()
        })
    }

    /// Name the kana group drilled (`dakuten-k`, if any) and add a contrast step after a group for
    /// each of `confusions` (the key of the item asked for, what it was mixed up with) whose first
    /// item is in it, up to [`MAX_CONTRASTS`].
    pub fn planned(mut self, set: Option<String>, confusions: Vec<(String, DrillItem)>) -> Self {
        let planned = plan(&self.items, &confusions);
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

    /// The readings of these items could not be confirmed: they are practised, never recorded.
    pub fn unverified(mut self, keys: Vec<String>) -> Self {
        self.unverified = keys;
        self
    }

    /// Whether the result on `key` stays out of the spaced review.
    fn unrecorded(&self, key: &str) -> bool {
        self.practice_only.iter().any(|k| k == key) || self.unverified.iter().any(|k| k == key)
    }

    /// What is spoken for `item`: its text, or its kana when the voice may read the text another
    /// way than the one taught (the reading is not confirmed, or the dictionary has another) or
    /// the text has a blank in it.
    fn said<'a>(&'a self, item: &'a DrillItem) -> &'a str {
        if item.alt.is_some() || item.blank.is_some() || self.unverified.contains(&item.key) {
            &item.kana
        } else {
            &item.text
        }
    }

    /// The day's allowance of new kana is used up by this set: the end does not offer a next one.
    pub fn limited(mut self, reached: bool) -> Self {
        self.limit_reached = reached;
        self
    }

    /// The text of the item with this key, for what is said to the learner.
    fn name_of<'a>(&'a self, key: &'a str) -> &'a str {
        self.items
            .iter()
            .find(|i| i.key == key)
            .map_or(key, DrillItem::written)
    }

    /// The items that are asked (a note is only heard).
    fn asked(&self) -> impl Iterator<Item = &DrillItem> {
        self.items.iter().filter(|i| !i.is_note())
    }

    /// How many items are asked.
    fn total(&self) -> usize {
        self.asked().count()
    }

    /// Whether the set was passed: at least 3 in 4 of its items right.
    pub fn passed(&self) -> bool {
        self.right * PASS_DEN >= self.total() as u32 * PASS_NUM
    }

    /// The drill is going badly: two pairs were disputed, or five kana were missed. The voice
    /// check is offered then.
    pub fn struggling(&self) -> bool {
        self.loosened.len() >= 2 || self.missed.len() >= 5
    }

    /// The script of the kana drilled, from its set or its items; `None` for a mix or for
    /// anything but kana.
    pub fn script(&self) -> Option<crate::kana::rows::Script> {
        use crate::kana::rows::Script;
        if !self.items.iter().all(DrillItem::is_kana) {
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

    /// Is the learner's next answer in English, graded on the transcript? Only a recall of a
    /// meaning is: repeating the Japanese word before it is graded by sound.
    pub fn answering_in_english(&self) -> bool {
        self.at < self.steps.len()
            && matches!(self.stage(), Stage::Recall | Stage::Retry)
            && self.current().kind.spec().in_english
    }

    /// Is the answer being waited for one or two sounds: a meeting, a recall or a retry of
    /// something of at most two moras? A note, a contrast or an English answer is not.
    pub fn expects_short_answer(&self) -> bool {
        self.at < self.steps.len()
            && matches!(self.stage(), Stage::Meet | Stage::Recall | Stage::Retry)
            && !self.answering_in_english()
            && (1..=SHORT_MORAS)
                .contains(&ctc::moras(&ctc::to_hiragana(self.current().cue_kana())).len())
    }

    /// Whether the learner may say the last miss was right.
    pub fn disputable(&self) -> bool {
        self.last_miss.is_some()
    }

    /// The keys of the items asked, in order.
    pub fn keys(&self) -> Vec<String> {
        self.asked().map(|i| i.key.clone()).collect()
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

    /// A recall (or a retry) whose answer has not been shown yet.
    pub fn recalling(&self) -> bool {
        matches!(self.stage(), Stage::Recall | Stage::Retry) && !self.revealed
    }

    /// Forget the half-done try on the current item, for a drill that is picked up again.
    pub fn rewind(&mut self) {
        self.tries = 0;
        self.revealed = false;
        self.reported = false;
        self.pause_advised = false;
        self.unrelated_run = 0;
        self.unsure_run = 0;
        self.grey_used = false;
        self.last_miss = None;
    }
}

#[cfg(test)]
mod kind_tests;
#[cfg(test)]
mod tests;
