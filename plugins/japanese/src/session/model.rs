//! What the model is told and what Emily is told to do while practising: the note for the
//! model's next message, how to listen, what `show` and `result` do, and the check-in.

use super::*;

/// Reviews that must be due before the tutor suggests practice on its own.
pub const CHECK_IN_MIN_DUE: usize = 5;

/// Words about the subject itself that the recogniser must not turn into "But you can't see."
const STT_TERMS: &[&str] = &[
    "Kanji",
    "Hiragana",
    "Katakana",
    "kana",
    "dakuten",
    "handakuten",
    "romaji",
];

/// What is said when the learner has been quiet through a follow-up window.
const NUDGE: &str = "Take your time. Say \"I don't know\" if you're stuck.";

/// What `shown` is as a drill item, so a turn can be classified against it.
fn shown_item(shown: &Shown) -> DrillItem {
    DrillItem {
        key: shown.text.clone(),
        text: shown.text.clone(),
        kana: shown.kana.clone(),
        romaji: romaji::to_romaji(&shown.kana),
        ..DrillItem::default()
    }
}

/// What the model is told after the voice check was offered.
const OFFER_NOTE: &str = " The voice check was offered. If the learner agrees, call japanese \
    tuning mode=calibrate; if not, carry on.";

/// What is said when nothing is on the card to wait for.
const PLAIN_NUDGE: &str = "Take your time.";

/// What the model is told after a drill ended and the learner may ask for more.
const FINISHED_NOTE: &str = " The drill ended. If they ask for more or another, call japanese \
    start or drill (they run a drill that grades by itself); do not make up exercises or scores.";

/// What the model is told after a drill was paused.
const PAUSED_NOTE: &str = " The drill was paused because the learner seemed to be doing \
    something else. Ask what they want; japanese start with the same focus resumes it.";

/// The follow-up window while practising: a learner looks at the kana and thinks, and a short
/// window ended the conversation.
const FOLLOW_UP_SECS: u32 = 30;

/// The note for the model after a turn graded against what it showed. `None` when the audio
/// was not an attempt at it (the model should not trust the scorer then).
fn hear_note(shown: &Shown, check: &Check, limits: &Limits) -> Option<String> {
    let verdict = check.verdict(limits);
    if verdict == Verdict::Unrelated {
        return None;
    }
    let heard = romaji::to_romaji(&check.heard);
    let target = romaji::to_romaji(&shown.kana);
    let result = match verdict {
        Verdict::Sound(..) => format!(": not right, the sound was {heard} not {target}"),
        _ => ", sounds right".to_owned(),
    };
    Some(format!(
        "The recogniser checked this turn against 「{}」: heard 「{}」 ({heard}){result}.",
        shown.text, check.heard
    ))
}

impl Shared {
    /// Is the answer Emily listens for next one or two short sounds? A meeting, a recall or a
    /// retry of a short kana or word, or a take of the voice check.
    pub fn expects_short_answer(&self) -> bool {
        let state = self.lock();
        state.voice.is_some()
            || state
                .drill
                .as_ref()
                .is_some_and(Drill::expects_short_answer)
    }

    /// The whole sentences the drill says again and again, for Emily to have ready. Only with
    /// the scorer, since the drill is spoken ahead of time only then.
    pub fn fixed_speech(&self) -> Vec<String> {
        if !self.checker.available() {
            return Vec::new();
        }
        let mut lines: Vec<String> = Vec::new();
        for line in crate::engine::FIXED_LINES
            .iter()
            .chain(voicecheck::FIXED_LINES)
        {
            if !lines.iter().any(|l| l == line) {
                lines.push((*line).to_owned());
            }
        }
        lines
    }

    /// The model put `shown` on the card. A drill that runs is not touched: it goes on grading
    /// against its own item, and the answer to a side question is only an aside. Returns the
    /// drill's prompt then, for the model to say after its answer. With no drill, `shown` is what
    /// the next unclaimed turn is graded against.
    pub fn shown(&self, shown: Shown) -> Option<String> {
        let mut state = self.lock();
        state.undo = None;
        state.heard_note = None;
        state.after.next = None;
        state.paused = false;
        if let Some(drill) = &state.drill {
            return Some(drill.prompt());
        }
        // The model teaches something of its own now: "more" no longer means the old set.
        state.after.kept = None;
        state.after.pending = false;
        state.last_shown = Some(shown);
        self.checker.prewarm();
        None
    }

    /// Look at a turn the drill did not claim. While practice is on and no drill runs, a short
    /// turn is graded against the item the model last showed and the result is kept for the
    /// next note: the transcript is English speech-to-text and misreads short Japanese.
    pub fn hear(&self, turn: &TurnInput) {
        let shown = {
            let mut state = self.lock();
            state.heard_note = None;
            // Whatever this turn is, a finished set's offer of "more" is over.
            state.after.next = None;
            if state.focus.is_none() || state.drill.is_some() || state.voice.is_some() {
                return;
            }
            state.last_shown.clone()
        };
        let Some(shown) = shown else {
            return;
        };
        // Only a turn that could be an attempt at the shown item is graded: not a sentence.
        let item = shown_item(&shown);
        let secs = seconds(&turn.audio);
        let heard = classify(&turn.text, turn.confidence, secs, &item);
        if secs > max_seconds_for(&shown.kana) || heard == Heard::Other {
            return;
        }
        // The scorer may load or run for a moment: outside the lock.
        let Some(check) = self.checker.check(&turn.audio, &shown.kana, None) else {
            return;
        };
        // A single kana the model showed is judged with the learner's tuning, like a drill's.
        let check = if self.table.is_kana(&shown.text) {
            let tuning = self.lock().tuning.clone();
            check.tuned(&tuning, self.config.strictness.limits().margin)
        } else {
            check
        };
        // A bare "Yes." or "Again." may be plain English: say something only if it sounded
        // right, never "not right" for what was not an attempt.
        let limits = self.config.strictness.limits();
        if heard != Heard::Attempt
            && matches!(
                check.verdict(&limits),
                crate::score::ctc::Verdict::Sound(..) | crate::score::ctc::Verdict::Unrelated
            )
        {
            return;
        }
        let Some(note) = hear_note(&shown, &check, &limits) else {
            return;
        };
        let mut state = self.lock();
        // Practice may have ended while listening.
        if state.focus.is_some() && state.last_shown.as_ref() == Some(&shown) {
            state.heard_note = Some(note);
        }
    }

    /// Record how an attempt at `text` went by hand, for a learner the plugin cannot listen to
    /// (no scoring model). Only a kana or an item in the deck can be recorded, and a right answer
    /// counts as Hard at best: nobody checked it. Returns the next item that is due, if any.
    pub fn record(&self, text: &str, correct: bool) -> Result<Option<Item>, String> {
        if self.checker.available() {
            return Err(
                "The drill grades every attempt by itself: do not call result. Start a \
                        drill with start or drill."
                    .to_owned(),
            );
        }
        let mut state = self.lock();
        let key = if self.table.is_kana(text) {
            text.to_owned()
        } else if state.deck.get(text).is_some() {
            facet_key(Kind::Say, text)
        } else {
            return Err(format!(
                "「{text}」 is not a kana or an item the learner was taught: teach it first with \
                 drill, which checks its reading."
            ));
        };
        state.undo = None;
        state.after.next = None;
        state.after.kept = None;
        state.after.pending = false;
        let grade = if correct { Grade::Hard } else { Grade::Again };
        self.note_result(&mut state, &key, grade);
        Ok(self.due_items(&state).into_iter().next())
    }

    /// Something worth saying unprompted: enough reviews are due, none were practised today and
    /// no practice is on. Fixed English text, so it costs nothing. The app decides whether it is
    /// spoken (quiet hours, the daily limit, the user's mute).
    pub fn check_in(&self) -> Option<emily_plugin::CheckIn> {
        let state = self.lock();
        if state.focus.is_some() {
            return None;
        }
        let today = (self.today)();
        let due = self.due_count(&state);
        if due < CHECK_IN_MIN_DUE || state.progress.practised_on(today) {
            return None;
        }
        Some(emily_plugin::CheckIn {
            kind: "tutor_due",
            text: format!("You have {due} Japanese reviews waiting. Want a quick practice?"),
        })
    }

    /// The note for the model's next message while practice is on.
    pub fn note(&self) -> Option<String> {
        let mut state = self.lock();
        let focus = state.focus?;
        let row = state
            .row
            .as_ref()
            .map_or(String::new(), |row| format!(", row {row}"));
        let mut note = format!(
            "Japanese practice on ({}{row}). Today: {} done, {} correct",
            focus.name(),
            state.done,
            state.correct
        );
        if !state.weak.is_empty() {
            let weak: Vec<&str> = state
                .weak
                .iter()
                .rev()
                .take(3)
                .map(String::as_str)
                .collect();
            note.push_str(&format!("; weak: {}", weak.join(", ")));
        }
        if !state.pitch_weak.is_empty() {
            let words: Vec<&str> = state
                .pitch_weak
                .iter()
                .rev()
                .take(3)
                .map(String::as_str)
                .collect();
            note.push_str(&format!("; pitch to practise: {}", words.join(", ")));
        }
        note.push('.');
        // The learner line is in the `start` result; the note repeats it once, then leaves it out.
        if std::mem::take(&mut state.profile_pending) {
            note.push(' ');
            note.push_str(&self.profile(&state).line());
        }
        if let Some(voice) = &state.voice {
            let (at, of) = voice.place();
            note.push_str(&format!(
                " A voice check runs by itself: take {at} of {of}, 「{}」. It is not graded and \
                 keeps only numbers. Say nothing about the attempts; the plugin asks for each one.",
                voice.current()
            ));
        } else if let Some(drill) = &state.drill {
            note.push(' ');
            note.push_str(&drill.note());
        } else {
            let asks_more =
                state.after.kept.is_some() || state.focus.is_some_and(Focus::planned_by_model);
            if asks_more && std::mem::take(&mut state.after.pending) {
                note.push_str(FINISHED_NOTE);
            }
            if state.paused {
                note.push_str(PAUSED_NOTE);
            }
            if let Some(shown) = &state.last_shown {
                note.push_str(&format!(" Last shown: 「{}」", shown.text));
                if let Some(hint) = &shown.hint {
                    note.push_str(&format!(", shape hint: \"{hint}\""));
                }
                note.push('.');
            }
        }
        if std::mem::take(&mut state.offer_pending) {
            note.push_str(OFFER_NOTE);
        }
        if let Some(heard) = &state.heard_note {
            note.push(' ');
            note.push_str(heard);
        }
        Some(note)
    }

    /// How to listen while practising: English and Japanese, a pause long enough to think, and
    /// a long follow-up window with a spoken nudge. A turn the recogniser is unsure of is kept
    /// (short Japanese is often heard as doubtful English), so the learner is never told "I
    /// didn't catch that". While a drill runs (it exists only with the scorer) the attempt is
    /// graded from the audio, so the app makes the transcript fast and keeps it whatever its
    /// confidence; it then reads English only, whatever `languages` says.
    pub fn listen_policy(&self) -> Option<ListenPolicy> {
        let state = self.lock();
        state.focus?;
        let drill = state.drill.as_ref();
        let drilling = drill.is_some() || state.voice.is_some();
        // An English answer is read from the transcript, in English, and the words it may be
        // are given to the recogniser. Everything else is graded from the audio.
        let unscored = drill.is_some_and(Drill::is_unscored);
        let english = drill
            .filter(|d| d.answering_in_english() && state.voice.is_none())
            .map(Drill::current);
        let mut vocabulary: Vec<String> = STT_TERMS.iter().map(|t| (*t).to_owned()).collect();
        if let Some(item) = english {
            vocabulary.extend(item.accepted());
        }
        Some(ListenPolicy {
            languages: Some(if english.is_some() {
                vec!["en".to_owned()]
            } else {
                vec!["en".to_owned(), "ja".to_owned()]
            }),
            min_end_silence_ms: Some(self.config.pause_ms),
            audio_graded: (drilling && english.is_none() && !unscored).then_some(true),
            min_follow_up_secs: Some(FOLLOW_UP_SECS),
            keep_doubtful: Some(true),
            nudge: Some(if drilling { NUDGE } else { PLAIN_NUDGE }.to_owned()),
            vocabulary,
        })
    }
}
