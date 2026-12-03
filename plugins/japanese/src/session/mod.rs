//! The state of the tutor, shared by the tool and the plugin: is practice on, what was done,
//! the saved progress, and what to practise next.
//!
//! One [`Shared`] sits behind an `Arc`. The tool changes it (`start`, `stop`, `result`); the
//! plugin reads it for [`note`](Shared::note) and [`listen_policy`](Shared::listen_policy), so
//! the listening policy and the note always agree with what the tool did.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::NaiveDate;
use emily_plugin::{Card, CardSink, ListenPolicy, TurnInput, TurnReply};
use serde::{Deserialize, Serialize};

mod model;
mod start;
mod turn;
mod voice;

use crate::config::Config;
use crate::curriculum::cards::{self, Dealt};
use crate::curriculum::{Curriculum, Item, MAX_START_CHARS, MAX_START_ITEMS, Scope, review};
use crate::engine::{Command, Drill, DrillItem, Stage, Step};
use crate::heard::{
    Heard, More, Offer, Voice, classify, is_acknowledgement, max_seconds_for, more_kind,
    more_request, offer_answer, says_it_was_right, self_report, voice_request,
};
use crate::items::parse::Draft;
use crate::items::{Deck, Trust, migrate, verify};
use crate::kana::Table;
use crate::kana::rows::Script;
use crate::profile::{KnownKana, Profile, Taught};
use crate::reading::Analyzer;
use crate::romaji;
use crate::saved::{self, Saved};
use crate::score::tune::Dispute;
use crate::score::{Check, Checker, Limits, Tuning, Verdict};
use crate::srs::schedule::Grade;
use crate::srs::{Entry, Progress};
use crate::voicecheck::{self, VoiceCheck};

/// What the practice is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Focus {
    /// Words, phrases, grammar or conversation: whatever the model plans and sends as cards.
    Words,
    /// Kana (hiragana, then katakana), row by row.
    Kana,
    /// Kanji, with the words that use them.
    Kanji,
    /// Everything that is due, from the deck and the kana, with no model.
    Review,
}

impl Focus {
    /// Every focus, with the name used in the tool and the note.
    pub const ALL: [(Focus, &'static str); 4] = [
        (Focus::Words, "words"),
        (Focus::Kana, "kana"),
        (Focus::Kanji, "kanji"),
        (Focus::Review, "review"),
    ];

    /// Parse the tool's `focus` (`None` = words).
    pub fn parse(text: Option<&str>) -> Option<Self> {
        match text.map(str::trim) {
            None | Some("") => Some(Self::Words),
            Some(name) => Self::ALL.iter().find(|(_, n)| *n == name).map(|(f, _)| *f),
        }
    }

    /// The name used in the tool and the note.
    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(focus, _)| *focus == self)
            .map_or("words", |(_, name)| name)
    }

    /// Whether the model plans this practice (and sends cards) instead of the plugin picking
    /// the items.
    pub fn planned_by_model(self) -> bool {
        matches!(self, Self::Words | Self::Kanji)
    }
}

/// What a claimed turn changed, kept so the turn can be taken back (the user carried on
/// talking before the reply was heard).
struct Undo {
    progress: Progress,
    done: u32,
    correct: u32,
    weak: Vec<String>,
    drill: Option<Drill>,
    pitch_weak: Vec<String>,
    miss_before: Option<(String, Option<Entry>)>,
    tuning: Tuning,
    voice: Option<VoiceCheck>,
}

/// What the model last put on the card with `show`: the item it is teaching now.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    /// As shown.
    pub text: String,
    /// Its reading in kana: what a turn is graded against.
    pub kana: String,
    /// The shape hint for a kana (or each kana of a short text), when there is one.
    pub hint: Option<String>,
}

/// What `start` did.
#[derive(Debug, Default)]
pub struct Started {
    /// The items to hand to the model (empty when a saved drill was picked up again).
    pub items: Vec<Item>,
    /// A drill saved earlier the same day was resumed instead of starting a new one.
    pub resumed: bool,
    /// Nothing is new today, and this many are due (the same review would start again): nothing
    /// was started; "yes" or "more" reviews them.
    pub nothing_new: Option<usize>,
}

/// How a `start` is made.
#[derive(Debug, Default)]
struct Opts {
    /// Start the review even when nothing is new and the same one was done today.
    force: bool,
    /// How the kana lesson was asked for.
    scope: Scope,
}

/// What follows a set that ended: what "more" starts, the set itself for "I said it right", and
/// whether it was passed.
#[derive(Default)]
struct AfterSet {
    /// What "more" starts right after a set: the focus and the row.
    next: Option<(Focus, Option<String>)>,
    /// What "more" starts, kept through the turns that went to the model: only a clear ask
    /// ("more", "another one") uses it, not a bare "yes".
    kept: Option<(Focus, Option<String>)>,
    /// The drill that just ended, so "I said it right" can still correct its last miss.
    drill: Option<Drill>,
    /// The set that just ended was not passed (under 3 in 4 right).
    failed: bool,
    /// The items of the set that just ended, for "again" after a drill with no row.
    keys: Vec<String>,
    /// The day a drill last ended.
    day: Option<NaiveDate>,
    /// "More" reviews what is due even though nothing is new (the learner was told so).
    force: bool,
    /// The next note says the drill ended (once).
    pending: bool,
}

impl AfterSet {
    /// Forget the set that ended: nothing is offered, nothing can be taken back.
    fn forget(&mut self) {
        self.next = None;
        self.kept = None;
        self.drill = None;
    }
}

/// The practice session so far.
#[derive(Default)]
struct State {
    /// How the kana lesson was asked for.
    scope: Scope,
    /// What follows the set that just ended.
    after: AfterSet,
    /// `None` = practice is off.
    focus: Option<Focus>,
    progress: Progress,
    /// Everything the model taught, kept for reviews.
    deck: Deck,
    done: u32,
    correct: u32,
    /// Words answered wrong and not yet right again, newest last.
    weak: Vec<String>,
    /// The drill that runs by itself, if any.
    drill: Option<Drill>,
    /// Words said right with the wrong pitch, newest last.
    pitch_weak: Vec<String>,
    /// How things were before the last claimed turn was answered.
    undo: Option<Undo>,
    /// What the recogniser made of the last unclaimed turn, for the model's next note.
    heard_note: Option<String>,
    /// The kana row asked for (focus kana only).
    row: Option<String>,
    /// What `show` last put on the card.
    last_shown: Option<Shown>,
    /// A drill cut off earlier (the conversation ended, or it was paused).
    saved: Option<Saved>,
    /// The drill was paused because the learner seemed to be doing something else.
    paused: bool,
    /// The drill running now was picked up from `saved`.
    resumed: bool,
    /// Teach the shapes of kana before phrases (the learner's preference, from the profile).
    shapes_first: bool,
    /// The next note carries the learner line (once, after `start`).
    profile_pending: bool,
    /// The last miss that was recorded, and what its entry was before: (key, entry).
    miss_before: Option<(String, Option<Entry>)>,
    /// The teaching rules were sent in this conversation.
    rules_sent: bool,
    /// The user turn the rules were last sent in.
    rules_turn: u64,
    /// The learner's tuning to their voice, pair by pair.
    tuning: Tuning,
    /// The voice check that is running, if any.
    voice: Option<VoiceCheck>,
    /// The voice check was offered already in this practice.
    offered: bool,
    /// The next note tells the model the check was offered.
    offer_pending: bool,
    /// The offer stands: "yes" starts the check and "no thanks" declines it, until any other
    /// turn the plugin answers.
    offer_open: bool,
}

/// Everything the tool and the plugin share.
pub struct Shared {
    pub(crate) config: Config,
    pub(crate) table: &'static Table,
    pub(crate) analyzer: Arc<dyn Analyzer>,
    pub(crate) checker: Arc<dyn Checker>,
    pub(crate) ui: CardSink,
    today: Box<dyn Fn() -> NaiveDate + Send + Sync>,
    /// Where a cut-off drill is kept (`None` = nowhere, tests).
    saved_path: Option<PathBuf>,
    /// Where the learner profile is kept (`None` = nowhere, tests).
    profile_path: Option<PathBuf>,
    state: Mutex<State>,
}

/// How many user turns after the rules were sent they go out again.
pub const RULES_AGAIN_AFTER: u64 = 12;

impl Shared {
    /// Build the shared state. `today` is the clock (injected so tests are deterministic).
    pub fn new(
        config: Config,
        table: &'static Table,
        progress: Progress,
        analyzer: Arc<dyn Analyzer>,
        checker: Arc<dyn Checker>,
        ui: CardSink,
        today: impl Fn() -> NaiveDate + Send + Sync + 'static,
    ) -> Self {
        Self {
            config,
            table,
            analyzer,
            checker,
            ui,
            today: Box::new(today),
            saved_path: None,
            profile_path: None,
            state: Mutex::new(State {
                progress,
                shapes_first: true,
                ..State::default()
            }),
        }
    }

    /// Keep the deck in the file at `path` and take what is there. The first time, the words the
    /// learner had practised before the deck existed are copied into it (see [`migrate`]).
    pub fn keeping_deck_at(mut self, path: PathBuf) -> Self {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        state.deck = Deck::load(&path);
        let copied = migrate::migrate(&mut state.deck, &state.progress);
        if copied > 0 {
            tracing::info!(
                copied,
                "words practised before the deck were copied into it"
            );
        }
        if let Err(error) = state.deck.save() {
            tracing::warn!(%error, "could not save the Japanese deck");
        }
        self
    }

    /// Keep the voice tuning in the file at `path` (a bad one is kept as `.bak`), and take what
    /// is there.
    pub fn keeping_tuning_at(mut self, path: PathBuf) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .tuning = Tuning::load(&path);
        self
    }

    /// Keep the learner profile in the file at `path`, and take the saved preference from it.
    pub fn keeping_profile_at(mut self, path: PathBuf) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .shapes_first = Profile::load_preference(&path);
        self.profile_path = Some(path);
        self
    }

    /// Keep a cut-off drill in the file at `path`, and pick up the one already there.
    pub fn keeping_drill_at(mut self, path: PathBuf) -> Self {
        let saved = Saved::load(&path);
        self.state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .saved = saved;
        self.saved_path = Some(path);
        self
    }

    /// How things are now, to put back when the turn is taken back.
    fn snapshot(state: &State) -> Undo {
        Undo {
            progress: state.progress.clone(),
            done: state.done,
            correct: state.correct,
            weak: state.weak.clone(),
            drill: state.drill.clone(),
            pitch_weak: state.pitch_weak.clone(),
            miss_before: state.miss_before.clone(),
            tuning: state.tuning.clone(),
            voice: state.voice.clone(),
        }
    }

    /// The curriculum as this session asks for it.
    fn curriculum<'a>(&'a self, state: &'a State) -> Curriculum<'a> {
        Curriculum {
            progress: &state.progress,
            deck: &state.deck,
            table: self.table,
            today: (self.today)(),
            new_per_day: self.config.new_per_day as usize,
            scope: &state.scope,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether practice is on (tests).
    #[cfg(test)]
    pub fn is_on(&self) -> bool {
        self.lock().focus.is_some()
    }

    /// Whether the teaching rules have to be sent now, in user turn `turn`: once per
    /// conversation, and again after [`RULES_AGAIN_AFTER`] user turns, because the agent shortens
    /// old long tool results and the rules may be gone from its history by then.
    pub fn rules_needed(&self, turn: u64) -> bool {
        let mut state = self.lock();
        let due = !state.rules_sent || turn.saturating_sub(state.rules_turn) >= RULES_AGAIN_AFTER;
        if due {
            state.rules_sent = true;
            state.rules_turn = turn;
        }
        due
    }

    /// Write the deck, or say why not.
    fn save_deck(&self, state: &State) {
        if let Err(error) = state.deck.save() {
            tracing::warn!(%error, "could not save the Japanese deck");
        }
    }

    /// The kana the learner has started.
    pub fn known_kana(&self) -> KnownKana {
        KnownKana::from_progress(&self.lock().progress, self.table)
    }

    /// The meaning of `text` if it was taught (it is in the deck).
    pub fn taught_meaning(&self, text: &str) -> Option<String> {
        self.lock()
            .deck
            .get(text)
            .and_then(|item| item.meaning().map(str::to_owned))
    }

    /// How many reviews are due today: only what can be asked (a kana, or an item of the deck).
    fn due_count(&self, state: &State) -> usize {
        review::due_count(&state.progress, &state.deck, self.table, (self.today)())
    }

    /// The learner profile as it stands.
    fn profile(&self, state: &State) -> Profile {
        let taught = Taught::count(
            &state.deck,
            &state.progress,
            (self.today)(),
            self.due_count(state),
        );
        Profile::build(&state.progress, self.table, state.shapes_first).with_taught(taught)
    }

    /// Set whether kana come before phrases: with `false` words and phrases are not held back
    /// for kana the learner has not started. Saved in the profile. Returns the new profile line.
    pub fn set_shapes_first(&self, on: bool) -> String {
        let mut state = self.lock();
        state.shapes_first = on;
        self.save_profile(&state);
        self.profile(&state).line()
    }

    /// The one-line learner profile, for the model.
    pub fn profile_line(&self) -> String {
        self.profile(&self.lock()).line()
    }

    /// Save the progress and the learner profile.
    fn persist(&self, state: &State) {
        if let Err(error) = state.progress.save() {
            tracing::warn!(%error, "could not save the Japanese progress");
        }
        self.save_profile(state);
    }

    /// Save the learner profile.
    fn save_profile(&self, state: &State) {
        if let Some(path) = &self.profile_path {
            self.profile(state).save(path);
        }
    }

    /// The first line and card of the drill `start` began (or picked up again), if any.
    pub fn drill_opening(&self) -> Option<(String, Card)> {
        let state = self.lock();
        let drill = state.drill.as_ref()?;
        Some(if state.resumed {
            drill.resume_opening()
        } else {
            drill.opening()
        })
    }

    /// Whether a drill is running.
    pub fn has_drill(&self) -> bool {
        self.lock().drill.is_some()
    }

    /// The credit the card shows for the Japanese voice.
    fn credit(&self) -> Option<String> {
        let speaker = self.config.voice_spec().split('/').next()?.trim();
        (!speaker.is_empty()).then(|| format!("VOICEVOX:{speaker}"))
    }

    /// Switch practice off; returns the one-line summary. A saved drill is forgotten: the
    /// learner said stop.
    pub fn stop(&self) -> String {
        self.stop_keeping(false)
    }

    /// The conversation ended: practice goes, but a drill that was running is kept for the next
    /// lesson the same day.
    pub fn end_session(&self) {
        self.stop_keeping(true);
    }

    fn stop_keeping(&self, keep_drill: bool) -> String {
        let mut state = self.lock();
        state.undo = None;
        state.heard_note = None;
        state.last_shown = None;
        state.after.forget();
        state.after.force = false;
        state.paused = false;
        // The conversation is over, and so is what it knew: the rules go out again next time.
        if keep_drill {
            state.rules_sent = false;
        }
        // A voice check ends with it; the drill that waited for it is the one that is kept.
        if let Some(mut voice) = state.voice.take() {
            state.drill = state.drill.take().or_else(|| voice.take_parked());
        }
        state.offer_pending = false;
        state.offer_open = false;
        match state.drill.take() {
            Some(drill) if keep_drill => self.save_drill(&mut state, drill),
            _ if !keep_drill => self.clear_saved(&mut state),
            _ => {}
        }
        state.row = None;
        let was_on = state.focus.take().is_some();
        let summary = match (was_on, state.done) {
            (false, _) => "Practice was not on.".to_owned(),
            (true, 0) => "Practice stopped. Nothing was practised.".to_owned(),
            (true, done) => {
                let mut text = format!("Practice stopped. {done} done, {} correct", state.correct);
                if !state.weak.is_empty() {
                    text.push_str(&format!("; still weak: {}", state.weak.join(", ")));
                }
                if !state.pitch_weak.is_empty() {
                    text.push_str(&format!("; pitch: {}", state.pitch_weak.join(", ")));
                }
                text.push('.');
                text
            }
        };
        state.done = 0;
        state.correct = 0;
        state.weak.clear();
        state.pitch_weak.clear();
        summary
    }

    /// End only the running drill; practice stays on. Returns a one-line summary.
    pub fn stop_drill(&self) -> String {
        let mut state = self.lock();
        if state.voice.is_some() {
            state.undo = None;
            let (line, _) = self.end_voice_check(&mut state);
            return format!("Voice check stopped; practice is still on. {line}")
                .trim_end()
                .to_owned();
        }
        state.undo = None;
        state.heard_note = None;
        state.after.forget();
        self.clear_saved(&mut state);
        if state.drill.take().is_none() {
            return "No drill was running.".to_owned();
        }
        format!(
            "Drill stopped; practice is still on. {} done, {} correct.",
            state.done, state.correct
        )
    }

    /// Log a mix-up as if it had been heard (tests).
    #[cfg(test)]
    pub(crate) fn log_confusion(&self, target: &str, heard: &str) {
        self.lock().progress.confuse(target, heard);
    }

    /// The learner has started every hiragana, long ago (tests of words and phrases).
    #[cfg(test)]
    pub(crate) fn know_all_kana(&self) {
        let mut state = self.lock();
        for kana in self.table.hiragana() {
            state.progress.know_for_tests(&kana.char);
        }
    }

    /// The saved entry for `key` (tests).
    #[cfg(test)]
    pub(crate) fn entry(&self, key: &str) -> Option<crate::srs::Entry> {
        self.lock().progress.get(key).cloned()
    }

    /// How often `target` was mixed up with `heard` (tests).
    #[cfg(test)]
    pub(crate) fn confusion_count(&self, target: &str, heard: &str) -> u32 {
        self.lock().progress.confusion_count(target, heard)
    }

    /// Count an answer the way the drill does, Hard when right (tests).
    #[cfg(test)]
    pub(crate) fn count_for_tests(&self, key: &str, correct: bool) {
        let grade = if correct { Grade::Hard } else { Grade::Again };
        self.note_result(&mut self.lock(), key, grade);
    }

    /// Record an answer as if it had been given today (tests).
    #[cfg(test)]
    pub(crate) fn answer_for_tests(&self, key: &str, correct: bool) {
        let today = (self.today)();
        self.lock().progress.record(key, correct, today);
    }
}

/// The start of Emily's reply to "I said it right" on a miss.
const DISPUTE_LEAD: &str = "Okay, counted as right.";

/// Seconds of 16 kHz audio.
fn seconds(audio: &[f32]) -> f32 {
    audio.len() as f32 / 16_000.0
}
