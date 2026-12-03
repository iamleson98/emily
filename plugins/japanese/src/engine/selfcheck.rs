//! A drill with nothing to listen with (no scoring model): the learner says it, the answer is
//! shown, and they say whether they got it. Nobody checked it, so a right answer is recorded as
//! Hard at best. English answers are still graded on the transcript. A step that is only copied
//! (a new kana, a repeat, a comparison) says once that it cannot be checked by ear.

use super::{Drill, Stage, Step};
use crate::srs::schedule::Grade;

impl Drill {
    /// Whether this drill can listen to the learner. One that cannot relies on their own word
    /// (see [`Drill::self_check`]).
    pub fn listening(mut self, listens: bool) -> Self {
        self.unscored = !listens;
        self
    }

    /// Whether the drill relies on the learner's own word (see [`Drill::listening`]).
    pub fn is_unscored(&self) -> bool {
        self.unscored
    }

    /// A turn that would be graded by ear if the drill could hear: a recall shows the answer and
    /// asks "Did you get it?" (`yes` is the answer to that, once asked); every other step is
    /// said and moves on, since nothing can check a repeat.
    pub fn self_check(&mut self, yes: Option<bool>) -> Step {
        self.turns += 1;
        let item = self.current().clone();
        if !matches!(self.stage(), Stage::Recall) {
            let lead = if std::mem::replace(&mut self.unchecked_told, true) {
                "Okay."
            } else {
                "Okay. I can't check repeats by ear, so I only listen."
            };
            return self.advance(lead.to_owned(), None);
        }
        if !self.reported {
            self.reported = true;
            self.revealed = true;
            let line = format!(
                "I can't check that by ear. {} Did you get it?",
                self.reveal_line(&item).replace(" Say it.", "")
            );
            return self.say(line, None, None);
        }
        let Some(right) = yes else {
            return self.say("Did you get it?".to_owned(), None, None);
        };
        let counted = !self.unrecorded(&item.key);
        if right {
            self.right += 1;
            self.right_keys.push(item.key.clone());
        } else {
            self.missed.push(item.key.clone());
        }
        let grade = if right { Grade::Hard } else { Grade::Again };
        let record = counted.then(|| (item.key.clone(), grade));
        let lead = if right {
            "Okay."
        } else {
            "Okay, we'll come back to it."
        };
        self.advance(lead.to_owned(), record)
    }
}
