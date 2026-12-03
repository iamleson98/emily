//! What the learner can say besides an attempt, and how the drill moves on and ends.

use emily_plugin::Segment;

use super::{Command, Drill, MAX_LOOSENED, MissKind, Stage, Step};
use crate::grading::speech::slow;
use crate::kana::rows;
use crate::srs::schedule::Grade;

impl Drill {
    /// Act on a command.
    pub fn command(&mut self, command: Command) -> Step {
        let item = self.current().clone();
        if self.stage() == Stage::Note {
            // Only "skip" moves on without hearing it; the rest is the note once more.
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
                let record =
                    (self.stage() == Stage::Recall).then(|| (item.key.clone(), Grade::Again));
                self.revealed = true;
                self.tries = 0;
                if record.is_some() {
                    self.missed.push(item.key.clone());
                    self.ask_again_later(&item.key);
                }
                let step = self.say(self.reveal_line(&item), None, record);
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
    pub(super) fn dispute(&mut self) -> Step {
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
    pub(super) fn dispute_miss(&mut self) -> Step {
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
                let record = Some((item.key.clone(), Grade::Hard));
                let mut step = if on_it {
                    self.advance("Okay, counted as right.".to_owned(), record)
                } else if over {
                    Step {
                        speech: format!(
                            "Okay, counted as right. That makes {} of {} right.",
                            self.right,
                            self.total()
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
    pub(super) fn advance(&mut self, lead: String, record: Option<(String, Grade)>) -> Step {
        self.tries = 0;
        self.revealed = false;
        self.reported = false;
        self.pause_advised = false;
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
        let n = self.total();
        let name = self.set.as_deref().map_or_else(
            || "set".to_owned(),
            |s| format!("{} set", rows::spoken_set(s)),
        );
        let mut end = format!("{lead} That's the {name}: {} of {n} right.", self.right);
        if !self.missed.is_empty() {
            let missed: Vec<String> = self
                .missed
                .iter()
                .map(|k| format!("「{}」", self.name_of(k)))
                .collect();
            end.push_str(&format!(" We'll review {} again soon.", missed.join(" ")));
        }
        if !self.pitch_missed.is_empty() {
            let words: Vec<String> = self
                .pitch_missed
                .iter()
                .map(|k| format!("「{}」", self.name_of(k)))
                .collect();
            end.push_str(&format!(" Pitch to practise: {}.", words.join(" ")));
        }
        // A new kana that was skipped is still unstarted: "next" would start it again.
        let skipped = self.items.iter().any(|i| {
            i.is_kana()
                && i.fresh
                && !self.right_keys.contains(&i.key)
                && !self.missed.contains(&i.key)
        });
        let next = self
            .next
            .as_deref()
            .map(|n| if skipped { "the rest of this row" } else { n });
        match next {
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
            finished: true,
            ..Step::default()
        }
    }

    pub(super) fn say(
        &self,
        speech: String,
        map: Option<Vec<Segment>>,
        record: Option<(String, Grade)>,
    ) -> Step {
        Step {
            speech,
            card: self.card(map),
            record,
            ..Step::default()
        }
    }
}
