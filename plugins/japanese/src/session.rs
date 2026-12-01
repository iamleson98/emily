//! The state of the tutor, shared by the tool and the plugin: is practice on, what was done,
//! the saved progress, and what to practise next.
//!
//! One [`Shared`] sits behind an `Arc`. The tool changes it (`start`, `stop`, `result`); the
//! plugin reads it for [`note`](Shared::note) and [`listen_policy`](Shared::listen_policy), so
//! the listening policy and the note always agree with what the tool did.

use std::sync::{Arc, Mutex, MutexGuard};

use chrono::NaiveDate;
use emily_plugin::{Card, CardSink, ListenPolicy, TurnInput, TurnReply};

use crate::config::Config;
use crate::content::{Pack, Vocab};
use crate::drill::{Drill, DrillItem, Kind, Step};
use crate::heard::{Heard, classify};
use crate::progress::Progress;
use crate::reading::{Analyzer, word_tones};
use crate::score::Checker;

/// Most items `start` hands over.
pub const MAX_START_ITEMS: usize = 8;
/// Most characters of items `start` hands over (about 800).
pub const MAX_START_CHARS: usize = 800;

/// What the practice is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// Vocabulary, in the beginner path.
    Words,
    /// Everyday expressions (greetings and set phrases).
    Phrases,
    /// Hiragana, row by row.
    Kana,
    /// Talking: the words are material for short role-plays.
    Conversation,
}

impl Focus {
    /// Parse the tool's `focus` (`None` = words).
    pub fn parse(text: Option<&str>) -> Option<Self> {
        match text.map(str::trim) {
            None | Some("") | Some("words") => Some(Self::Words),
            Some("phrases") => Some(Self::Phrases),
            Some("kana") => Some(Self::Kana),
            Some("conversation") => Some(Self::Conversation),
            Some(_) => None,
        }
    }

    /// The name used in the tool and the note.
    pub fn name(self) -> &'static str {
        match self {
            Self::Words => "words",
            Self::Phrases => "phrases",
            Self::Kana => "kana",
            Self::Conversation => "conversation",
        }
    }
}

/// One thing to practise.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// What is recorded in the progress: the word as written, or the kana.
    pub key: String,
    /// The reading to show above the word, when it differs.
    pub ruby: Option<String>,
    /// A short gloss for the card (the meaning, or the romaji of a kana).
    pub gloss: String,
    /// The one line the model reads.
    pub line: String,
    /// The item as a drill practises it.
    pub drill: DrillItem,
}

/// `word (reading, romaji): meaning`, plus `. e.g. example` when asked.
pub fn vocab_line(v: &Vocab, with_example: bool) -> String {
    let reading = match (v.reading != v.word, v.romaji.is_empty()) {
        (true, false) => format!(" ({}, {})", v.reading, v.romaji),
        (true, true) => format!(" ({})", v.reading),
        (false, false) => format!(" ({})", v.romaji),
        (false, true) => String::new(),
    };
    let mut line = format!("{}{reading}: {}", v.word, v.meaning);
    if let (true, Some(example)) = (with_example, &v.example_jp) {
        line.push_str(". e.g. ");
        line.push_str(example);
    }
    line
}

fn vocab_item(v: &Vocab) -> Item {
    Item {
        key: v.word.clone(),
        ruby: (v.reading != v.word).then(|| v.reading.clone()),
        gloss: v.meaning.clone(),
        line: vocab_line(v, true),
        drill: DrillItem {
            key: v.word.clone(),
            text: v.word.clone(),
            kana: v.reading.clone(),
            romaji: v.romaji.clone(),
            meaning: Some(v.meaning.clone()),
            hint: None,
            fresh: false,
            tones: None,
        },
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
}

/// The practice session so far.
struct State {
    /// `None` = practice is off.
    focus: Option<Focus>,
    progress: Progress,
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
}

/// Everything the tool and the plugin share.
pub struct Shared {
    pub(crate) config: Config,
    pub(crate) pack: &'static Pack,
    pub(crate) analyzer: Arc<dyn Analyzer>,
    pub(crate) checker: Arc<dyn Checker>,
    pub(crate) ui: CardSink,
    today: Box<dyn Fn() -> NaiveDate + Send + Sync>,
    state: Mutex<State>,
}

impl Shared {
    /// Build the shared state. `today` is the clock (injected so tests are deterministic).
    pub fn new(
        config: Config,
        pack: &'static Pack,
        progress: Progress,
        analyzer: Arc<dyn Analyzer>,
        checker: Arc<dyn Checker>,
        ui: CardSink,
        today: impl Fn() -> NaiveDate + Send + Sync + 'static,
    ) -> Self {
        Self {
            config,
            pack,
            analyzer,
            checker,
            ui,
            today: Box::new(today),
            state: Mutex::new(State {
                focus: None,
                progress,
                done: 0,
                correct: 0,
                weak: Vec::new(),
                drill: None,
                pitch_weak: Vec::new(),
                undo: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether practice is on.
    pub fn is_on(&self) -> bool {
        self.lock().focus.is_some()
    }

    /// Switch practice on for `focus` with fresh counters; returns the items to start with
    /// (at most [`MAX_START_ITEMS`] and [`MAX_START_CHARS`] characters).
    pub fn start(&self, focus: Focus) -> Vec<Item> {
        // Reading the words may load VOICEVOX, so do it before taking the lock.
        let mut state = self.lock();
        state.focus = Some(focus);
        state.done = 0;
        state.correct = 0;
        state.weak.clear();
        state.pitch_weak.clear();
        let mut items = self.items(&state, focus);
        items.truncate(MAX_START_ITEMS);
        let mut chars = 0;
        let mut keep = 0;
        for item in &items {
            chars += item.line.chars().count();
            if keep > 0 && chars > MAX_START_CHARS {
                break;
            }
            keep += 1;
        }
        items.truncate(keep);
        // With the scorer, words, phrases and kana run as a drill that grades by listening.
        state.drill = None;
        if focus != Focus::Conversation && self.checker.available() {
            let kind = if focus == Focus::Kana {
                Kind::Kana
            } else {
                Kind::Word
            };
            let mut drill_items: Vec<DrillItem> = items.iter().map(|i| i.drill.clone()).collect();
            for item in &mut drill_items {
                if kind == Kind::Word {
                    item.tones = word_tones(self.analyzer.as_ref(), &item.text, &item.kana);
                } else {
                    item.fresh = !state.progress.started(&item.key);
                }
            }
            state.undo = None;
            state.drill = Drill::new(kind, drill_items, self.credit());
            self.checker.prewarm();
        }
        items
    }

    /// The first line and card of the drill `start` began, if it began one.
    pub fn drill_opening(&self) -> Option<(String, Card)> {
        self.lock().drill.as_ref().map(Drill::opening)
    }

    /// The credit the card shows for the Japanese voice.
    fn credit(&self) -> Option<String> {
        let speaker = self.config.voice_spec().split('/').next()?.trim();
        (!speaker.is_empty()).then(|| format!("VOICEVOX:{speaker}"))
    }

    /// Whether this turn belongs to the running drill (an attempt or a drill command).
    pub fn claims(&self, turn: &TurnInput) -> bool {
        let state = self.lock();
        let Some(drill) = &state.drill else {
            return false;
        };
        classify(
            &turn.text,
            turn.confidence,
            seconds(&turn.audio),
            drill.current(),
        ) != Heard::Other
    }

    /// Answer a claimed turn: grade the attempt (blocking: the scorer may load) or act on the
    /// command, save the result, and say what comes next.
    pub fn answer(&self, turn: &TurnInput) -> TurnReply {
        let (heard, item) = {
            let mut state = self.lock();
            state.undo = None;
            let Some(drill) = &state.drill else {
                return TurnReply::default();
            };
            let item = drill.current().clone();
            (
                classify(&turn.text, turn.confidence, seconds(&turn.audio), &item),
                item,
            )
        };
        let check = match heard {
            Heard::Attempt => self
                .checker
                .check(&turn.audio, &item.kana, item.tones.as_deref()),
            _ => None,
        };
        let mut state = self.lock();
        let Some(drill) = state.drill.as_mut() else {
            return TurnReply::default();
        };
        // The drill may have moved on while scoring (it cannot today; be safe).
        if drill.current().key != item.key {
            return TurnReply::default();
        }
        state.undo = Some(Undo {
            progress: state.progress.clone(),
            done: state.done,
            correct: state.correct,
            weak: state.weak.clone(),
            drill: state.drill.clone(),
            pitch_weak: state.pitch_weak.clone(),
        });
        let Some(drill) = state.drill.as_mut() else {
            return TurnReply::default();
        };
        let step: Step = match heard {
            Heard::Command(command) => drill.command(command),
            _ => drill.attempt(check.as_ref(), &self.config.strictness.limits()),
        };
        if step.finished {
            state.drill = None;
        }
        if let Some((key, correct)) = &step.record {
            self.note_result(&mut state, key, *correct);
        }
        if let Some(key) = &step.pitch_miss {
            state.pitch_weak.retain(|w| w != key);
            state.pitch_weak.push(key.clone());
        }
        TurnReply {
            speech: step.speech,
            card: Some(step.card),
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
        if let Err(error) = state.progress.save() {
            tracing::warn!(%error, "could not save the Japanese progress");
        }
    }

    /// Switch practice off; returns the one-line summary.
    pub fn stop(&self) -> String {
        let mut state = self.lock();
        state.undo = None;
        state.drill = None;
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

    /// Record how an attempt at `text` went, save the progress, and return the next item, if
    /// any. Pack words are recorded under their written form, so the model may pass the reading.
    pub fn record(&self, text: &str, correct: bool) -> Option<Item> {
        // A kana character is recorded as itself (え is also the reading of 絵).
        let key = if self.pack.is_hiragana(text) {
            text.to_owned()
        } else {
            self.pack
                .find(text)
                .map_or_else(|| text.to_owned(), |v| v.word.clone())
        };
        let mut state = self.lock();
        state.undo = None;
        self.note_result(&mut state, &key, correct);
        let focus = state.focus.unwrap_or(Focus::Words);
        self.items(&state, focus).into_iter().next()
    }

    /// Save one result and count it in today's session.
    fn note_result(&self, state: &mut State, key: &str, correct: bool) {
        state.progress.record(key, correct, (self.today)());
        if let Err(error) = state.progress.save() {
            tracing::warn!(%error, "could not save the Japanese progress");
        }
        state.done += 1;
        state.weak.retain(|w| w != key);
        if correct {
            state.correct += 1;
        } else {
            state.weak.push(key.to_owned());
        }
    }

    /// What to practise now for `focus`: due items, then new ones.
    fn items(&self, state: &State, focus: Focus) -> Vec<Item> {
        let today = (self.today)();
        let new_per_day = self.config.new_per_day as usize;
        match focus {
            Focus::Words | Focus::Conversation | Focus::Phrases => {
                let phrases = focus == Focus::Phrases;
                let universe: Vec<&Vocab> = self
                    .pack
                    .path()
                    .filter(|v| !phrases || v.pos == "expression")
                    .collect();
                let keys: Vec<&str> = universe.iter().map(|v| v.word.as_str()).collect();
                state
                    .progress
                    .plan(today, new_per_day, &keys)
                    .iter()
                    .filter_map(|key| universe.iter().find(|v| v.word == *key).copied())
                    .map(vocab_item)
                    .collect()
            }
            Focus::Kana => {
                let kana: Vec<_> = self.pack.hiragana().collect();
                let chars: Vec<&str> = kana.iter().map(|k| k.char.as_str()).collect();
                let mut keys = state.progress.plan(today, 0, &chars);
                // New kana: the first unstarted row (cut to fit), then whole rows while they fit.
                let mut rows: Vec<(&str, Vec<&str>)> = Vec::new();
                for k in kana.iter().filter(|k| !state.progress.started(&k.char)) {
                    match rows.last_mut() {
                        Some((row, chars)) if *row == k.row => chars.push(&k.char),
                        _ => rows.push((&k.row, vec![&k.char])),
                    }
                }
                let mut first = true;
                for (_, chars) in rows {
                    let room = MAX_START_ITEMS.saturating_sub(keys.len());
                    if room == 0 || (!first && chars.len() > room) {
                        break;
                    }
                    keys.extend(chars.into_iter().take(room).map(str::to_owned));
                    first = false;
                }
                keys.iter()
                    .filter_map(|key| kana.iter().find(|k| k.char == *key))
                    .map(|k| Item {
                        key: k.char.clone(),
                        ruby: None,
                        gloss: k.romaji.clone(),
                        line: format!("{} ({})", k.char, k.romaji),
                        drill: DrillItem {
                            key: k.char.clone(),
                            text: k.char.clone(),
                            kana: k.char.clone(),
                            romaji: k.romaji.clone(),
                            meaning: None,
                            hint: crate::hints::shape(&k.char),
                            fresh: false,
                            tones: None,
                        },
                    })
                    .collect()
            }
        }
    }

    /// The saved entry for `key` (tests).
    #[cfg(test)]
    pub(crate) fn entry(&self, key: &str) -> Option<crate::progress::Entry> {
        self.lock().progress.get(key).cloned()
    }

    /// The note for the model's next message while practice is on.
    pub fn note(&self) -> Option<String> {
        let state = self.lock();
        let focus = state.focus?;
        let mut note = format!(
            "Japanese practice on ({}). Today: {} done, {} correct",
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
        if let Some(drill) = &state.drill {
            note.push(' ');
            note.push_str(&drill.note());
        }
        Some(note)
    }

    /// How to listen while practising: English and Japanese, and a pause long enough to think.
    /// While a drill runs (it exists only with the scorer) the attempt is graded from the audio,
    /// so the app makes the transcript fast and keeps it whatever its confidence; it then reads
    /// English only, whatever `languages` says.
    pub fn listen_policy(&self) -> Option<ListenPolicy> {
        self.is_on().then(|| ListenPolicy {
            languages: Some(vec!["en".to_owned(), "ja".to_owned()]),
            min_end_silence_ms: Some(self.config.pause_ms),
            audio_graded: self.lock().drill.is_some().then_some(true),
        })
    }
}

/// Seconds of 16 kHz audio.
fn seconds(audio: &[f32]) -> f32 {
    audio.len() as f32 / 16_000.0
}
