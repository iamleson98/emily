//! One turn of a drill: whether it is the drill's (`claims`), what the learner did (`answer`:
//! route, score, settle), what a step changes (`apply`), "I said it right", and taking a turn
//! back.

use super::*;

/// How the drill's current step is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A teaching line: listened to, never graded.
    Note,
    /// In English, graded on the transcript.
    English,
    /// By ear, but nothing can listen: the learner says whether they got it.
    SelfCheck,
    /// By ear, graded by the scorer.
    Sound,
}

/// A turn at a drill, read under the lock before anything slow happens.
struct Routed {
    item: DrillItem,
    heard: Heard,
    mode: Mode,
    /// The learner's tuning, for a kana.
    tuning: Option<Tuning>,
}

impl Routed {
    /// Whether the audio is for the scorer: an attempt, at a step that is graded by ear.
    fn scored(&self) -> bool {
        self.mode == Mode::Sound
            && matches!(
                self.heard,
                Heard::Attempt | Heard::Unsure | Heard::CommandOrAttempt(_)
            )
    }
}

/// The log line for one judged attempt: the rival that decided, its gain before and after the
/// learner's tuning, the margin and the verdict. Kana and numbers only.
fn log_judged(item: &DrillItem, check: &Check, limits: &Limits, attempted: bool) {
    let verdict = match check.verdict(limits) {
        Verdict::Fine => "fine",
        Verdict::Sound(..) => "sound",
        Verdict::Length(..) => "length",
        Verdict::Pitch(_) => "pitch",
        Verdict::Unrelated => "unrelated",
    };
    let (rival, raw, extra, mixed) = check.picked.as_ref().map_or(("", 0.0, 0.0, false), |p| {
        (
            p.pair.split_once('>').map_or("", |(_, said)| said),
            p.raw,
            p.extra,
            p.mixed,
        )
    });
    tracing::info!(
        kana = %item.kana,
        rival,
        raw_gain = (raw * 10.0).round() / 10.0,
        adjusted_gain = ((raw - extra) * 10.0).round() / 10.0,
        margin = limits.margin,
        mixed,
        verdict,
        attempted,
        "attempt judged"
    );
}

/// The word of the deck that `check` heard instead of `item`: the audio sounds like it and not like
/// anything that is right for the item. `None` for a kana, and for any other sound.
fn word_heard(deck: &Deck, item: &DrillItem, check: &Check) -> Option<String> {
    let right = |kana: &str| verify::same_sound(kana, &check.heard);
    if item.is_kana() || item.targets().iter().any(|t| right(t.kana)) {
        return None;
    }
    deck.iter()
        .find(|d| d.text != item.text && right(&d.kana))
        .map(|d| d.text.clone())
}

/// The longest turn that can ask for "more" after a set.
const MAX_MORE_SECS: f32 = 3.0;

/// What to show as the user's words for a missed attempt: `heard: ka · target: ga`. Only a wrong
/// sound, a wrong length or audio that was no attempt: a right attempt keeps the transcript.
fn miss_line(check: &Check, limits: &Limits, hide_target: bool) -> Option<String> {
    if check.heard.is_empty()
        || !matches!(
            check.verdict(limits),
            Verdict::Sound(..) | Verdict::Length(..) | Verdict::Unrelated
        )
    {
        return None;
    }
    let heard = romaji::to_romaji(&check.heard);
    let target = romaji::to_romaji(&check.target);
    // A recall has not shown the answer yet: do not give it away.
    (!heard.trim().is_empty()).then(|| {
        if hide_target {
            format!("heard: {heard}")
        } else {
            format!("heard: {heard} · target: {target}")
        }
    })
}

impl Shared {
    /// Whether this turn belongs to the running drill (an attempt or a drill command), or, with
    /// no drill and a finished set behind it, asks for the next set.
    pub fn claims(&self, turn: &TurnInput) -> bool {
        let state = self.lock();
        let secs = seconds(&turn.audio);
        // The offer of the voice check stands until another turn is answered here.
        if state.offer_open && offer_answer(&turn.text).is_some() {
            return true;
        }
        // "Voice check", "stop the voice check" and "reset my voice tuning" are answered here
        // while practice is on; a check that runs is not started again.
        match voice_request(&turn.text) {
            Some(Voice::Check) if state.focus.is_some() && state.voice.is_none() => return true,
            Some(Voice::Reset) if state.focus.is_some() => return true,
            Some(Voice::Stop) if state.voice.is_some() => return true,
            _ => {}
        }
        // A voice check hears every attempt and command, whatever the drill was.
        if let Some(voice) = &state.voice {
            let item = self.voice_item(voice.current());
            return classify(&turn.text, turn.confidence, secs, &item) != Heard::Other;
        }
        let Some(drill) = &state.drill else {
            if state.focus.is_none() || secs > MAX_MORE_SECS {
                return false;
            }
            // A drill just ended: "I said it right" is answered here, whether or not there is
            // still a miss to take back.
            if says_it_was_right(&turn.text) {
                return state.after.drill.is_some();
            }
            // Right after a set a plain "yes" asks for the next one; a clear ask ("more",
            // "another one") still does after other turns went to the model.
            return (state.after.next.is_some() && more_kind(&turn.text).is_some())
                || (state.after.kept.is_some() && more_request(&turn.text).is_some());
        };
        // A rule is only listened to: "okay" or "I understand" belongs to it, not to the model.
        if drill.stage() == Stage::Note && is_acknowledgement(&turn.text) {
            return true;
        }
        classify(&turn.text, turn.confidence, secs, drill.current()) != Heard::Other
    }

    /// Answer a claimed turn: grade the attempt (blocking: the scorer may load) or act on the
    /// command, save the result, and say what comes next.
    pub fn answer(&self, turn: &TurnInput) -> TurnReply {
        // Whatever this turn is, the offer of the voice check is over after it.
        let offered = {
            let mut state = self.lock();
            state.offer_pending = false;
            std::mem::take(&mut state.offer_open)
        };
        if offered {
            match offer_answer(&turn.text) {
                Some(Offer::Yes) => return self.answer_voice_check(),
                Some(Offer::No) => return self.answer_declined(),
                None => {}
            }
        }
        let running = self.lock().voice.is_some();
        match voice_request(&turn.text) {
            Some(Voice::Reset) => return self.answer_reset(),
            Some(Voice::Check) if !running => return self.answer_voice_check(),
            Some(Voice::Stop) if running => return self.answer_voice_stop(),
            _ => {}
        }
        if running {
            return self.answer_voice(turn);
        }
        let Some(routed) = self.route(turn) else {
            if says_it_was_right(&turn.text) {
                return self.answer_finished_dispute();
            }
            return self.answer_more(&turn.text);
        };
        let limits = self.config.strictness.limits();
        let check = routed
            .scored()
            .then(|| self.score_turn(turn, &routed, &limits))
            .flatten();
        self.settle(turn, routed, check, &limits)
    }

    /// What the drill is waiting for and what the learner's turn was, read under one lock.
    /// `None` when no drill runs.
    fn route(&self, turn: &TurnInput) -> Option<Routed> {
        let mut state = self.lock();
        state.undo = None;
        state.heard_note = None;
        let drill = state.drill.as_ref()?;
        let item = drill.current().clone();
        let heard = classify(&turn.text, turn.confidence, seconds(&turn.audio), &item);
        let mode = if drill.stage() == Stage::Note {
            Mode::Note
        } else if drill.answering_in_english() {
            Mode::English
        } else if drill.is_unscored() {
            Mode::SelfCheck
        } else {
            Mode::Sound
        };
        // Tuning to the voice is for single kana only, not for the one-mora words (木, 火).
        let tuning = item.is_kana().then(|| state.tuning.clone());
        Some(Routed {
            item,
            heard,
            mode,
            tuning,
        })
    }

    /// Score the audio of an attempt (no lock is held: the scorer may load), tuned to the
    /// learner's voice when it is a kana.
    fn score_turn(&self, turn: &TurnInput, routed: &Routed, limits: &Limits) -> Option<Check> {
        let check = self.score(&turn.audio, routed, limits)?;
        Some(match &routed.tuning {
            Some(tuning) => check.tuned(tuning, limits.margin),
            None => check,
        })
    }

    /// Give the turn to the drill, save what it found and say what comes next.
    fn settle(
        &self,
        turn: &TurnInput,
        routed: Routed,
        check: Option<Check>,
        limits: &Limits,
    ) -> TurnReply {
        let Routed {
            item, heard, mode, ..
        } = routed;
        let mut state = self.lock();
        // The drill may have moved on while scoring (it cannot today; be safe).
        if state
            .drill
            .as_ref()
            .is_none_or(|d| d.current().key != item.key)
        {
            return TurnReply::default();
        }
        // How things were before this turn, to put back if it is taken back.
        state.undo = Some(Self::snapshot(&state));
        let mixed = check
            .as_ref()
            .and_then(|check| word_heard(&state.deck, &item, check));
        let Some(drill) = state.drill.as_mut() else {
            return TurnReply::default();
        };
        drill.mixed_with(mixed.clone());
        // A one-word command that may be a kana is an attempt if it sounded right.
        let sounds_right = check
            .as_ref()
            .is_some_and(|c| !matches!(c.verdict(limits), Verdict::Sound(..) | Verdict::Unrelated));
        let hide_target = drill.recalling();
        let (step, attempted): (Step, bool) = match (mode, heard) {
            (Mode::Note, Heard::Command(command) | Heard::CommandOrAttempt(command)) => {
                (drill.command(command), false)
            }
            (Mode::Note, _) => (
                drill.hear_rule(turn.text.chars().any(char::is_alphanumeric)),
                false,
            ),
            (Mode::English, Heard::Attempt | Heard::Unsure) => {
                (drill.hear_answer(&turn.text, turn.confidence), true)
            }
            (Mode::SelfCheck, Heard::Attempt | Heard::Unsure) => {
                (drill.self_check(self_report(&turn.text)), false)
            }
            (_, Heard::Command(command)) => (drill.command(command), false),
            (_, Heard::CommandOrAttempt(_)) if sounds_right => {
                (drill.attempt(check.as_ref(), limits), true)
            }
            (_, Heard::CommandOrAttempt(command)) => (drill.command(command), false),
            (_, Heard::Unsure) => (drill.unsure(check.as_ref(), limits), true),
            _ => (drill.attempt(check.as_ref(), limits), true),
        };
        // Another word said for this one, in an attempt that was not right: logged once a drill.
        let mixup = mixed
            .filter(|_| {
                attempted
                    && check
                        .as_ref()
                        .is_some_and(|c| c.verdict(limits) != Verdict::Fine)
            })
            .filter(|_| drill.first_mixup(&item.text));
        let heard_line = check
            .as_ref()
            .filter(|_| attempted)
            .and_then(|c| miss_line(c, limits, hide_target));
        if let Some(check) = &check {
            log_judged(&item, check, limits, attempted);
        }
        if let Some(said) = mixup {
            state.progress.confuse(&item.text, &said);
            self.persist(&state);
        }
        if step.finished {
            self.finish_drill(&mut state, step.paused);
        } else if let Some(drill) = state.drill.clone() {
            // Kept after every step, so a quit or an install loses nothing.
            self.save_drill(&mut state, drill);
        }
        self.apply(&mut state, &step);
        let mut speech = step.speech.clone();
        self.tune(&mut state, &step, check.as_ref(), &item, &mut speech);
        TurnReply {
            speech,
            card: Some(step.card),
            heard: heard_line,
        }
    }

    /// Score an attempt at `item` against every sound that is right for it (see
    /// [`DrillItem::targets`]) in one run of the model.
    fn score(&self, audio: &[f32], routed: &Routed, limits: &Limits) -> Option<Check> {
        let targets = routed.item.targets();
        self.checker.check_any(audio, &targets, limits)
    }

    /// Save what a step of the drill found: a result (taking the last miss back first when the
    /// learner said it was right), a mix-up, a pitch slip.
    pub(super) fn apply(&self, state: &mut State, step: &Step) {
        if let Some((key, grade)) = &step.record {
            if step.retract {
                self.take_back_miss(state, key);
            }
            self.note_result(state, key, *grade);
        }
        if let Some((target, said)) = &step.confusion {
            state.progress.confuse(target, said);
            self.persist(state);
        }
        if let Some((target, other)) = &step.settled {
            state.progress.relieve(target, other);
            self.persist(state);
        }
        if let Some(key) = &step.pitch_miss {
            state.pitch_weak.retain(|w| w != key);
            state.pitch_weak.push(key.clone());
        }
    }

    /// The learner says the last miss of the drill that just ended was right.
    pub(super) fn answer_finished_dispute(&self) -> TurnReply {
        let mut state = self.lock();
        let Some(mut drill) = state.after.drill.take().filter(Drill::disputable) else {
            return TurnReply {
                speech: "There's nothing to take back.".to_owned(),
                card: None,
                heard: None,
            };
        };
        let step = drill.command(Command::SaidRight);
        // One more right may make it a set that was passed.
        state.after.failed = !(drill.passed());
        state.after.drill = Some(drill);
        self.apply(&mut state, &step);
        TurnReply {
            speech: step.speech,
            card: Some(step.card),
            heard: None,
        }
    }

    /// Put the progress of `key` back as it was before the miss that was recorded for it, and
    /// forget that the miss was counted.
    pub(super) fn take_back_miss(&self, state: &mut State, key: &str) {
        let Some((missed, before)) = state.miss_before.take() else {
            return;
        };
        if missed != key {
            state.miss_before = Some((missed, before));
            return;
        }
        state.progress.restore(key, before);
        state.done = state.done.saturating_sub(1);
        state.weak.retain(|w| w != key);
    }

    /// The drill is over. A paused one is kept for later; a finished one is remembered as the
    /// set "more" repeats.
    pub(super) fn finish_drill(&self, state: &mut State, paused: bool) {
        let drill = state.drill.take();
        match drill {
            Some(drill) if paused => {
                self.save_drill(state, drill);
                state.paused = true;
            }
            _ => {
                self.clear_saved(state);
                let row = state
                    .row
                    .clone()
                    .or_else(|| drill.as_ref().and_then(|d| d.set().map(str::to_owned)));
                state.after.keys = drill.as_ref().map(Drill::keys).unwrap_or_default();
                state.after.day = Some((self.today)());
                state.after.failed = !(drill.as_ref().is_none_or(Drill::passed));
                // "More" starts the next set of a lesson the plugin plans; for one the model
                // planned, the model is asked (the note says so).
                state.after.next = state
                    .focus
                    .filter(|focus| !focus.planned_by_model())
                    .map(|focus| (focus, row));
                state.after.kept = state.after.next.clone();
                state.after.force = false;
                state.after.pending = true;
                state.after.drill = drill;
            }
        }
    }

    /// After a set: "next"/"more"/"continue" start the next one, "again" or "more practice"
    /// practise the same row once more, as review. The next set is the rest of the row when it
    /// has kana left, else the first later row (in teaching order) with kana not started.
    pub(super) fn answer_more(&self, said: &str) -> TurnReply {
        let (next, passed, force) = {
            let mut state = self.lock();
            let next = state.after.next.take().or_else(|| state.after.kept.take());
            state.after.kept = None;
            (
                next,
                !state.after.failed,
                std::mem::take(&mut state.after.force),
            )
        };
        let Some((focus, row)) = next else {
            return TurnReply::default();
        };
        // A set that was not passed is practised again before the next one.
        let again = more_kind(said) == Some(More::Again)
            || more_request(said) == Some(More::Again)
            || (focus == Focus::Kana && !passed && !force);
        let (row, review, only) = {
            let state = self.lock();
            match row {
                None if again && focus == Focus::Kana && !state.after.keys.is_empty() => {
                    (None, true, Some(state.after.keys.clone()))
                }
                None => (None, false, None),
                Some(r) if again => (Some(r), true, None),
                Some(r) if self.curriculum(&state).has_unstarted(&r) => (Some(r), false, None),
                Some(r) => (self.curriculum(&state).next_row_with_new(&r), false, None),
            }
        };
        let script = self.lock().scope.script;
        let opts = Opts {
            force,
            scope: Scope {
                review,
                only,
                capped: true,
                script,
            },
        };
        let mut started = self.start_with(focus, row.as_deref(), opts);
        // "Again" on a set with nothing practised (all skipped): none of it is started, so there
        // is nothing to review: teach it as it was.
        if review && started.items.is_empty() && started.nothing_new.is_none() && !force {
            let opts = Opts {
                scope: Scope {
                    capped: true,
                    ..Scope::default()
                },
                ..Opts::default()
            };
            started = self.start_with(focus, row.as_deref(), opts);
        }
        if let Some(due) = started.nothing_new {
            return TurnReply {
                speech: format!("Nothing new today; {due} are due. Say \"more\" to review them."),
                card: None,
                heard: None,
            };
        }
        match self.drill_opening() {
            Some((speech, card)) => TurnReply {
                speech,
                card: Some(card),
                heard: None,
            },
            None => TurnReply {
                speech: "That's all for today.".to_owned(),
                card: None,
                heard: None,
            },
        }
    }

    /// The last claimed turn was taken back before its reply was heard: put the drill, the
    /// session counts and the saved progress back as they were before it. Does nothing if
    /// something else has changed the practice since (a tool call, or practice stopped).
    pub fn take_back_turn(&self) {
        let mut state = self.lock();
        let Some(undo) = state.undo.take() else {
            return;
        };
        state.progress = undo.progress;
        state.done = undo.done;
        state.correct = undo.correct;
        state.weak = undo.weak;
        state.drill = undo.drill;
        state.pitch_weak = undo.pitch_weak;
        state.voice = undo.voice;
        // A dispute or a clean pass that moved the tuning goes back with the turn.
        if state.tuning != undo.tuning {
            state.tuning = undo.tuning;
            self.save_tuning(&state);
        }
        // The turn may have ended or paused the drill: it runs again.
        state.after.forget();
        state.after.pending = false;
        state.miss_before = undo.miss_before;
        self.clear_saved(&mut state);
        if let Some(drill) = state.drill.clone() {
            self.save_drill(&mut state, drill);
        }
        self.persist(&state);
    }

    /// Save one result and count it in today's session. A right answer that was `hard` (it
    /// needed a cue or the learner's own word) counts as a harder recall in the review.
    pub(super) fn note_result(&self, state: &mut State, key: &str, grade: Grade) {
        let correct = grade != Grade::Again;
        if !correct {
            state.miss_before = Some((key.to_owned(), state.progress.snapshot(key)));
        }
        state.progress.grade(key, grade, (self.today)());
        self.persist(state);
        state.done += 1;
        state.weak.retain(|w| w != key);
        if correct {
            state.correct += 1;
        } else {
            state.weak.push(key.to_owned());
        }
    }
}
