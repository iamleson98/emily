//! Grading an attempt: which verdict it earns, the hint after a miss, the retry at the end.

use emily_plugin::{Card, Segment, Tone};

use super::lines::PRAISE;
use super::{Drill, DrillItem, ITEM_MISS_LIMIT, LastMiss, MissKind, Stage, Step};
use crate::grading::speech::{
    at_punctuation, cue_hint, in_script, item_mora, mora_map, mora_text, pitch_hint, sound_hint,
};
use crate::grading::text::{self, Judged};
use crate::items::kind::Ladder;
use crate::kana::tips;
use crate::score::{Check, Fault, Limits, Verdict, ctc, fluency};
use crate::srs::schedule::Grade;

/// A competing wrong sound that wins by this share of the margin, but not by the whole margin, is
/// too close to call: the learner is asked once more and nothing is recorded.
const GREY_SHARE: f64 = 0.7;

impl Drill {
    /// Grade an attempt. `check` is `None` when the audio could not be scored. A sound
    /// fault comes first, then a length fault, then pitch (which only counts in practice;
    /// in recall the sounds were right, so it is recorded as right and kept for the summary).
    pub fn attempt(&mut self, check: Option<&Check>, limits: &Limits) -> Step {
        self.unsure_run = 0;
        if self.stage() == Stage::Note {
            return self.acknowledge();
        }
        self.grade(check, limits)
    }

    /// A turn at a note: if nothing but noise was heard the note is said again, once; anything
    /// else moves on.
    pub fn hear_rule(&mut self, said_something: bool) -> Step {
        if !said_something && self.rule_repeats == 0 {
            self.rule_repeats += 1;
            return self.say(self.prompt(), None, None);
        }
        self.acknowledge()
    }

    /// The learner heard the note (said anything but a command): move on, nothing is graded.
    pub fn acknowledge(&mut self) -> Step {
        self.turns += 1;
        self.advance("Okay.".to_owned(), None)
    }

    /// Grade an English answer (`mean`) from what was heard. Nothing usable is asked for again;
    /// a near miss (a likely mishearing) is asked once more and not counted; anything else is a
    /// miss, helped like any other.
    pub fn hear_answer(&mut self, heard: &str, confidence: Option<f32>) -> Step {
        self.unsure_run = 0;
        if self.stage() == Stage::Note {
            return self.acknowledge();
        }
        self.turns += 1;
        let item = self.current().clone();
        let judged = text::judge(&item.accepted(), heard, confidence);
        if judged != Judged::Unclear {
            self.unrelated_run = 0;
        }
        let practice = self.is_practice(&item);
        match judged {
            Judged::Unclear => self.not_an_attempt(&item, "I didn't catch that."),
            Judged::Right => self.pass(&item, practice),
            Judged::Near if !self.grey_used => {
                self.grey_used = true;
                let ask = format!("I'm not sure. I heard \"{}\". Once more?", heard.trim());
                self.say(ask, None, None)
            }
            Judged::Near | Judged::Wrong(_) => {
                let said = heard.trim().trim_end_matches(['.', '!', '?']).to_owned();
                let hint = format!("I heard \"{said}\". Not quite. {}", self.reveal_line(&item));
                let lead = format!("I heard \"{said}\". ");
                self.miss(&item, practice, hint, Vec::new(), None, Some(lead))
            }
        }
    }

    /// Grade `check` (see [`Drill::attempt`]). Audio that is not an attempt at the item is not
    /// graded: it is asked for again, and the second time in a row the drill is paused.
    pub(super) fn grade(&mut self, check: Option<&Check>, limits: &Limits) -> Step {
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
        if verdict != Verdict::Unrelated && self.said_whole_sentence(&item, check) {
            let line = format!("Just the missing word. {}", self.prompt());
            return self.say(line, None, None);
        }
        let mixed = self.said_word.take().filter(|_| self.recalling());
        match verdict {
            Verdict::Unrelated => match mixed {
                // Another word the learner was taught: a miss, and it is named.
                Some(word) if !item.is_kana() => {
                    let hint = format!("That was 「{word}」. Again: 「{}」.", self.said(&item));
                    let lead = format!("That was 「{word}」. ");
                    self.miss(&item, practice, hint, Vec::new(), None, Some(lead))
                }
                _ => {
                    // A recall has not shown the answer: do not name it.
                    let lead = if self.recalling() {
                        "That didn't sound like an answer.".to_owned()
                    } else {
                        format!("That didn't sound like 「{}」.", self.said(&item))
                    };
                    self.not_an_attempt(&item, &lead)
                }
            },
            Verdict::Fine => match self
                .too_close_to_call(check, limits)
                .or_else(|| self.advise_pause(&item, check))
            {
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
                self.miss(&item, practice, hint, map, None, None)
            }
            Verdict::Sound(mora, fault) => {
                self.sound_miss(&item, check, practice, (mora, fault), true)
            }
            Verdict::Length(mora, fault) => {
                self.sound_miss(&item, check, practice, (mora, fault), false)
            }
        }
    }

    /// A wrong sound (`wrong_sound`) or a cut-short length on `mora` (with its `fault`): the hint
    /// and the mora map, a tip on the second miss, the mix-up for the log, and the tuning pair.
    fn sound_miss(
        &mut self,
        item: &DrillItem,
        check: &Check,
        practice: bool,
        (mora, fault): (usize, &Fault),
        wrong_sound: bool,
    ) -> Step {
        // The mora is one of what the check aimed at: the sentence, the word of a cloze, or the
        // voice's other reading.
        let aim = DrillItem {
            kana: check.target.clone(),
            ..item.clone()
        };
        // The second miss of an item says how to make the sound, while it can try again; the
        // first, when the learner's own two sounds overlap and no amount of easing can help.
        let mixed = match (fault, &check.picked) {
            (Fault::Sound(said), Some(p)) => {
                p.mixed && p.pair == crate::score::tune::pair_key(&check.target, said)
            }
            _ => false,
        };
        let earlier = self.miss_counts.get(&item.key).copied().unwrap_or(0) >= 1;
        let tip = ((mixed || earlier) && !self.tipped.contains(&item.key))
            .then(|| tips::tip(&mora_text(&aim.kana, mora), fault))
            .flatten();
        let hint = sound_hint(&aim, self.to_copy(item, check), mora, fault, tip.as_deref());
        let map = mora_map(&aim, &[mora], Tone::Bad);
        let confusion = match (wrong_sound, fault) {
            (true, Fault::Sound(said)) => Some((item_mora(&aim, mora), in_script(item, said))),
            _ => None,
        };
        let pair = self.pair_of(item, mora, fault, check);
        let mut step = self.miss(item, practice, hint, map, tip, None);
        if let (Some(pair), Some(miss)) = (pair, self.last_miss.as_mut())
            && miss.key == item.key
            && miss.pair.is_none()
        {
            miss.pair = Some(pair);
        }
        step.confusion = confusion
            .filter(|(target, said)| target != said)
            .filter(|(target, _)| self.first_mixup(target));
        step
    }

    /// Whether this is the first time in the drill that `target` (a kana or a word) is logged as
    /// mixed up with something: it is logged once.
    pub fn first_mixup(&mut self, target: &str) -> bool {
        let first = !self.confused.iter().any(|t| t == target);
        if first {
            self.confused.push(target.to_owned());
        }
        first
    }

    /// The learner said this word they were taught (heard in the next attempt), which is not the
    /// one asked for.
    pub fn mixed_with(&mut self, word: Option<String>) {
        self.said_word = word;
    }

    /// Whether the learner said the whole sentence of a cloze where only its word is asked for.
    fn said_whole_sentence(&self, item: &DrillItem, check: &Check) -> bool {
        item.blank.is_some() && self.recalling() && check.target == item.kana
    }

    /// What to say as the sound to copy after a miss on `check`: the word of a cloze when that is
    /// what was attempted, else what the item is spoken as.
    fn to_copy<'a>(&'a self, item: &'a DrillItem, check: &Check) -> &'a str {
        match &item.blank {
            Some(blank) if blank.fill.kana == check.target => &blank.fill.kana,
            _ => self.said(item),
        }
    }

    /// A repeated sentence that was said right but with a stop in the middle (not at a comma): the
    /// learner is asked once more to say it in one breath. `None` for anything else (only a
    /// repeat of more than a kana is judged, only once per item, and never when the timing is in
    /// doubt). Practice only: nothing is recorded.
    fn advise_pause(&mut self, item: &DrillItem, check: &Check) -> Option<Step> {
        if self.stage() != Stage::Repeat || item.is_kana() || self.pause_advised {
            return None;
        }
        let gap = fluency::pause(check)
            .filter(|gap| !at_punctuation(item.written(), &check.target, gap.after))?;
        self.pause_advised = true;
        let line = format!(
            "You paused after 「{}」; try it in one breath: 「{}」.",
            mora_text(&check.target, gap.after),
            self.said(item)
        );
        Some(self.say(line, None, None))
    }

    /// The wrong sound of a miss on a one-mora kana: its pair (`が>あ`) and the gain it had
    /// before tuning. `None` for a longer target, or a fault that is not a wrong sound.
    pub(super) fn pair_of(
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
        if !item.is_kana() || ctc::moras(&ctc::to_hiragana(&item.kana)).len() != 1 {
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
    pub(super) fn is_practice(&self, item: &DrillItem) -> bool {
        self.stage() != Stage::Recall || self.revealed || self.unrecorded(&item.key)
    }

    /// A right-sounding attempt where a competing wrong sound came close to winning: the learner
    /// is asked once more (once per item) and nothing is counted. `None` when it is clearly right,
    /// or was already asked once.
    pub(super) fn too_close_to_call(&mut self, check: &Check, limits: &Limits) -> Option<Step> {
        if self.grey_used || check.worst(limits.margin * GREY_SHARE).is_none() {
            return None;
        }
        self.grey_used = true;
        let ask = format!("I'm not sure. I heard 「{}」. Once more?", check.heard);
        Some(self.say(ask, None, None))
    }

    /// Ask for the current item again: "Say X." while meeting it, else the stage's prompt.
    pub(super) fn ask(&self, item: &DrillItem) -> String {
        match self.stage() {
            Stage::Meet | Stage::Contrast => format!("Say 「{}」.", self.said(item)),
            _ => self.prompt(),
        }
    }

    /// The audio was not an attempt at the item (a stray sound, another language, something
    /// said to someone else): nothing is graded or recorded. Ask again, and the second time in
    /// a row pause the drill instead of asking a third time.
    pub(super) fn not_an_attempt(&mut self, item: &DrillItem, lead: &str) -> Step {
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
                finished: true,
                paused: true,
                ..Step::default()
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
        if self.stage() == Stage::Note {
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
    pub(super) fn pass(&mut self, item: &DrillItem, practice: bool) -> Step {
        self.last_miss = None;
        let praise = PRAISE[self.turns % PRAISE.len()];
        // A cue or a second ask was needed: right, but not clean.
        let grade = if self.tries > 0 || self.grey_used {
            Grade::Hard
        } else {
            Grade::Good
        };
        let record = (!practice).then(|| (item.key.clone(), grade));
        // A kana brought back only for a contrast counts in the set but is not recorded.
        let shown_right = record.is_some()
            || (self.stage() == Stage::Recall && !self.revealed && self.unrecorded(&item.key));
        if shown_right {
            self.right += 1;
            self.right_keys.push(item.key.clone());
        }
        // Naming the answer is for a sound; an English answer was just said by the learner.
        let lead = if self.recalling() && !item.kind.spec().in_english {
            format!("{praise} 「{}」.", self.said(item))
        } else {
            praise.to_owned()
        };
        let settled = (self.stage() == Stage::Contrast)
            .then(|| self.partner().map(|p| (item.text.clone(), p.text.clone())))
            .flatten();
        let mut step = self.advance(lead, record);
        step.settled = settled;
        step
    }

    /// A miss. Practice: one more try with `hint` (and the mora `map`), then move on; at once
    /// when the item was already missed [`ITEM_MISS_LIMIT`] times in this drill. A recall
    /// whose kind shows the answer at once does; one with a cue ladder is first helped with a
    /// cue, then shown. `tip` is the tip for the second miss of the item, if there is one, and
    /// `lead` what is said first (what was heard, when it was English or another word).
    pub(super) fn miss(
        &mut self,
        item: &DrillItem,
        practice: bool,
        hint: String,
        map: Vec<Segment>,
        tip: Option<String>,
        lead: Option<String>,
    ) -> Step {
        self.tries += 1;
        let stage = self.stage();
        let missed = self.miss_counts.entry(item.key.clone()).or_insert(0);
        *missed += 1;
        // Practice gives one more try, unless the item was missed too often in this drill.
        let again = practice && self.tries < 2 && *missed < ITEM_MISS_LIMIT;
        // A tip is only said where the learner can try again; the hint carries it already.
        if tip.is_some() && (!practice || again) {
            self.tipped.push(item.key.clone());
        }
        let tip = tip.map_or_else(String::new, |t| format!(" Tip: {t}"));
        let key = item.key.clone();
        let said = self.said(item).to_owned();
        if practice {
            if again {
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
        let heard = lead.unwrap_or_default();
        if item.kind.spec().ladder == Ladder::Cue && self.tries < 2 {
            self.last_miss = Some(LastMiss {
                key,
                kind: MissKind::Pending,
                stage,
                pair: None,
            });
            return self.say(
                format!("{heard}Not quite. {} Try again.{tip}", cue_hint(item)),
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
            format!("{heard}Not quite. {}{tip}", self.reveal_line(item)),
            None,
            Some((item.key.clone(), Grade::Again)),
        );
        Step {
            card: self.reveal_card(),
            ..step
        }
    }

    /// Remember a practice miss of `key`. If the miss of the same item that was recorded is still
    /// the last one, it stays: that is the one "I said it right" takes back.
    pub(super) fn note_practice_miss(&mut self, key: String, stage: Stage) {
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
    pub(super) fn reveal_miss(&mut self, item: &DrillItem) {
        self.revealed = true;
        self.tries = 0;
        self.missed.push(item.key.clone());
        self.ask_again_later(&item.key);
    }

    /// Add a retry of the item `key` at the end of the drill, once.
    pub(super) fn ask_again_later(&mut self, key: &str) {
        let Some(at) = self.items.iter().position(|i| i.key == key) else {
            return;
        };
        if !self.steps.contains(&(at, Stage::Retry)) {
            self.steps.push((at, Stage::Retry));
        }
    }
}
