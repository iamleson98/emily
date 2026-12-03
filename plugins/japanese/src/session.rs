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

use crate::config::Config;
use crate::content::{Kana, Pack, Vocab};
use crate::drill::{Command, Drill, DrillItem, Kind, Stage, Step};
use crate::heard::{
    Heard, More, Offer, Voice, classify, is_acknowledgement, max_seconds_for, more_kind,
    more_request, offer_answer, says_it_was_right, voice_request,
};
use crate::profile::{KnownKana, NOTABLE, Profile};
use crate::progress::{Entry, Progress};
use crate::reading::{Analyzer, spoken_kana, word_tones};
use crate::romaji;
use crate::rows::{self, Script};
use crate::saved::Saved;
use crate::score::tune::Dispute;
use crate::score::{Check, Checker, Limits, Tuning, Verdict};
use crate::voicecheck::{self, VoiceCheck};

/// Most items `start` hands over.
pub const MAX_START_ITEMS: usize = 8;
/// Most characters of items `start` hands over (about 800).
pub const MAX_START_CHARS: usize = 800;
/// Most due reviews a kana `start` with a `row` mixes in before the row's own kana.
const MAX_ROW_REVIEWS: usize = 3;

/// What the practice is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Focus {
    /// Vocabulary, in the beginner path.
    Words,
    /// Everyday expressions (greetings and set phrases).
    Phrases,
    /// Kana (hiragana, then katakana), row by row.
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

/// A kana as an item to practise.
fn kana_item(k: &Kana) -> Item {
    Item {
        key: k.char.clone(),
        ruby: None,
        gloss: k.romaji.clone(),
        line: format!("{} ({})", k.char, k.romaji),
        drill: DrillItem {
            key: k.char.clone(),
            text: k.char.clone(),
            // The scorer reads hiragana: a katakana kana is read the same way.
            kana: romaji::hiragana(&k.char),
            romaji: k.romaji.clone(),
            meaning: None,
            hint: crate::hints::shape(&k.char),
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
#[derive(Debug)]
pub struct Started {
    /// The items to hand to the model (empty when a saved drill was picked up again).
    pub items: Vec<Item>,
    /// A drill saved earlier the same day was resumed instead of starting a new one.
    pub resumed: bool,
    /// Words or phrases were asked for but the learner can read none of them yet: nothing was
    /// started, kana come first.
    pub needs_kana: bool,
    /// Nothing is new today, and this many are due (the same review would start again): nothing
    /// was started; "yes" or "more" reviews them.
    pub nothing_new: Option<usize>,
}

/// How a `start` is made.
#[derive(Debug, Default)]
struct Opts {
    /// A kana row is practised only with kana already started.
    review: bool,
    /// The kana to practise (a drill with no row, once more).
    only: Option<Vec<String>>,
    /// New kana are held to what `new_per_day` allows (the learner did not name a row).
    capped: bool,
    /// Start the review even when nothing is new and the same one was done today.
    force: bool,
    /// The script asked for (or being continued) when no row names one.
    script: Option<Script>,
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
    /// What the recogniser made of the last unclaimed turn, for the model's next note.
    heard_note: Option<String>,
    /// The kana row asked for (focus kana only).
    row: Option<String>,
    /// The script the learner is working in, from the row or the `script` asked for. With none,
    /// kana come hiragana first, then katakana.
    script: Option<Script>,
    /// What `show` last put on the card.
    last_shown: Option<Shown>,
    /// What "more" starts after a drill ended: the focus and the row.
    next_set: Option<(Focus, Option<String>)>,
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
    /// The items of the set that just ended, for "again" after a drill with no row.
    last_keys: Vec<String>,
    /// Practise exactly these kana (set by "again" after a drill with no row).
    only: Option<Vec<String>>,
    /// The kana row drill is a review of what was learned: no new kana are added.
    review: bool,
    /// New kana are held to `new_per_day`.
    capped: bool,
    /// What "more" starts, kept through the turns that went to the model: only a clear ask
    /// ("more", "another one") uses it, not a bare "yes".
    kept_set: Option<(Focus, Option<String>)>,
    /// The drill that just ended, so "I said it right" can still correct its last miss.
    finished: Option<Drill>,
    /// The set that just ended was passed (3 in 4 right).
    set_passed: bool,
    /// The day a drill last ended.
    last_day: Option<NaiveDate>,
    /// "More" reviews what is due even though nothing is new (the learner was told so).
    force_next: bool,
    /// The last miss that was recorded, and what its entry was before: (key, entry).
    miss_before: Option<(String, Option<Entry>)>,
    /// The teaching rules were sent in this conversation.
    rules_sent: bool,
    /// The user turn the rules were last sent in.
    rules_turn: u64,
    /// The next note says the drill ended (once).
    finished_pending: bool,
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
    pub(crate) pack: &'static Pack,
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

/// Reviews that must be due before the tutor suggests practice on its own.
pub const CHECK_IN_MIN_DUE: usize = 5;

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
            saved_path: None,
            profile_path: None,
            state: Mutex::new(State {
                focus: None,
                progress,
                done: 0,
                correct: 0,
                weak: Vec::new(),
                drill: None,
                pitch_weak: Vec::new(),
                undo: None,
                heard_note: None,
                row: None,
                script: None,
                last_shown: None,
                next_set: None,
                saved: None,
                paused: false,
                resumed: false,
                shapes_first: true,
                profile_pending: false,
                review: false,
                last_keys: Vec::new(),
                only: None,
                capped: false,
                kept_set: None,
                finished: None,
                set_passed: true,
                last_day: None,
                force_next: false,
                miss_before: None,
                rules_sent: false,
                rules_turn: 0,
                finished_pending: false,
                tuning: Tuning::default(),
                voice: None,
                offered: false,
                offer_pending: false,
                offer_open: false,
            }),
        }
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

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether practice is on.
    pub fn is_on(&self) -> bool {
        self.lock().focus.is_some()
    }

    /// Switch practice on for `focus` (and, for kana, the `row` and `script` asked for) with
    /// fresh counters.
    /// A drill saved earlier the same day for the same focus (and row, when one is given) is
    /// picked up again; anything else starts fresh and forgets the saved drill. Returns the
    /// items to hand over (at most [`MAX_START_ITEMS`] and [`MAX_START_CHARS`] characters). A
    /// drill that runs now is replaced.
    pub fn start(&self, focus: Focus, row: Option<&str>, script: Option<Script>) -> Started {
        // A row the learner named is theirs to choose; without one, `new_per_day` holds.
        let opts = Opts {
            capped: row.is_none(),
            script,
            ..Opts::default()
        };
        self.start_with(focus, row, opts)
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

    /// [`Shared::start`] with the options of [`Opts`].
    fn start_with(&self, focus: Focus, row: Option<&str>, opts: Opts) -> Started {
        let Opts {
            review,
            only,
            capped,
            force,
            script,
        } = opts;
        let mut state = self.lock();
        // The same focus, row and script while a drill runs: keep it where it is.
        let same = state.focus == Some(focus)
            && row.is_none_or(|r| state.row.as_deref() == Some(r))
            && script.is_none_or(|sc| {
                state.script == Some(sc) || state.drill.as_ref().and_then(Drill::script) == Some(sc)
            })
            && state.drill.is_some();
        if same {
            state.heard_note = None;
            state.next_set = None;
            state.undo = None;
            if let Some(drill) = state.drill.as_mut() {
                drill.rewind();
            }
            state.resumed = true;
            return Started {
                items: Vec::new(),
                resumed: true,
                needs_kana: false,
                nothing_new: None,
            };
        }
        // Words and phrases need kana the learner can read: with none, kana come first.
        if focus != Focus::Kana && self.readable_vocab(&state, focus).is_empty() {
            return Started {
                items: Vec::new(),
                resumed: false,
                needs_kana: true,
                nothing_new: None,
            };
        }
        let had_drill = state.drill.is_some();
        // A start that follows "nothing new today" for the same set is the go-ahead to review.
        let force =
            force || (state.force_next && state.kept_set == Some((focus, row.map(str::to_owned))));
        state.focus = Some(focus);
        state.row = row.map(str::to_owned);
        state.script = row.map(Script::of_row).or(script);
        state.review = review;
        state.only = only;
        state.capped = capped;
        state.kept_set = None;
        state.finished = None;
        state.force_next = false;
        state.profile_pending = true;
        state.heard_note = None;
        state.last_shown = None;
        state.next_set = None;
        state.paused = false;
        state.resumed = false;
        state.undo = None;
        state.drill = None;
        state.voice = None;
        state.offer_open = false;
        state.offer_pending = false;
        state.done = 0;
        state.correct = 0;
        state.weak.clear();
        state.pitch_weak.clear();
        if self.resume(&mut state, focus, row, script) {
            return Started {
                items: Vec::new(),
                resumed: true,
                needs_kana: false,
                nothing_new: None,
            };
        }
        self.clear_saved(&mut state);
        let items = self.first_items(&state, focus, row);
        // Nothing is new and a set was done today: the same review would only start again.
        let today = (self.today)();
        let due = items
            .iter()
            .filter(|i| state.progress.is_due(&i.key, today))
            .count();
        let fresh = items.iter().any(|i| !state.progress.started(&i.key));
        if !force
            && !review
            && !had_drill
            && !fresh
            && due > 0
            && state.last_day == Some(today)
            && focus != Focus::Conversation
        {
            state.next_set = Some((focus, row.map(str::to_owned)));
            state.kept_set = state.next_set.clone();
            state.force_next = true;
            state.finished_pending = true;
            return Started {
                items: Vec::new(),
                resumed: false,
                needs_kana: false,
                nothing_new: Some(due),
            };
        }
        // With the scorer, words, phrases and kana run as a drill that grades by listening.
        if focus != Focus::Conversation && self.checker.available() {
            let kind = if focus == Focus::Kana {
                Kind::Kana
            } else {
                Kind::Word
            };
            let mut drill_items: Vec<DrillItem> = items.iter().map(|i| i.drill.clone()).collect();
            let mut spoken = Vec::new();
            for item in &mut drill_items {
                if kind == Kind::Word {
                    item.tones = word_tones(self.analyzer.as_ref(), &item.text, &item.kana);
                    // The voice must say what is scored (日本 is にほん, not にっぽん).
                    if let Some(kana) = spoken_kana(self.analyzer.as_ref(), &item.text, &item.kana)
                    {
                        spoken.push((item.key.clone(), kana));
                    }
                } else {
                    item.fresh = !state.progress.started(&item.key);
                }
            }
            let confusions = self.contrast_candidates(&state, &items);
            let set = self.set_name(row, &drill_items);
            let known = KnownKana::from_progress(&state.progress, self.pack);
            // A kana brought back only for a contrast, and not due, must not move its box.
            let practice: Vec<String> = confusions
                .iter()
                .map(|(target, _)| target.clone())
                .filter(|t| state.progress.started(t) && !state.progress.is_due(t, today))
                .collect();
            let next = self.next_phrase(&state, set.as_deref(), &drill_items);
            // The next set would start new kana: is there room for them today, after this one?
            let fresh = drill_items.iter().filter(|i| i.fresh).count();
            let limit = next.is_some() && self.kana_room_today(&state) <= fresh;
            state.drill = Drill::new(kind, drill_items, self.credit()).map(|drill| {
                let drill = drill.knowing(known);
                match kind {
                    Kind::Kana => drill
                        .planned(set, confusions)
                        .practising(practice)
                        .then(next)
                        .limited(limit),
                    Kind::Word => drill.speaking(spoken),
                }
            });
            self.checker.prewarm();
        }
        self.save_profile(&state);
        Started {
            items,
            resumed: false,
            needs_kana: false,
            nothing_new: None,
        }
    }

    /// What "next" starts after the set `set`, for the end-of-set line: the rest of the row when
    /// kana are left in it, else the next row that has kana not started (the row `answer_more`
    /// starts). `None` when there is nothing more to teach.
    fn next_phrase(&self, state: &State, set: Option<&str>, items: &[DrillItem]) -> Option<String> {
        let set = set?;
        let left = |name: &str| {
            self.pack.kana().any(|k| {
                rows::in_row(name, k)
                    && !state.progress.started(&k.char)
                    && !items.iter().any(|i| i.key == k.char)
            })
        };
        if left(set) {
            return Some("the rest of this row".to_owned());
        }
        let mut current = set;
        while let Some(next) = rows::next_after(current) {
            if left(next) {
                return Some(rows::spoken_next(next));
            }
            current = next;
        }
        None
    }

    /// The first row after `row`, in teaching order, that still has kana not started.
    fn next_row_with_new(&self, state: &State, row: &str) -> Option<String> {
        let mut current = row;
        while let Some(next) = rows::next_after(current) {
            if self.has_unstarted(state, next) {
                return Some(next.to_owned());
            }
            current = next;
        }
        None
    }

    /// The kana group a drill is about: the row asked for, or the group of its new kana when they
    /// all come from one.
    fn set_name(&self, row: Option<&str>, items: &[DrillItem]) -> Option<String> {
        if let Some(row) = row {
            return Some(row.to_owned());
        }
        let groups: Vec<String> = items
            .iter()
            .filter(|i| i.fresh)
            .filter_map(|i| self.pack.kana().find(|k| k.char == i.key))
            .map(rows::group_of)
            .collect();
        let first = groups.first()?;
        groups.iter().all(|g| g == first).then(|| first.clone())
    }

    /// The confusions a drill over `items` may answer with a contrast step: mixed up at least
    /// [`NOTABLE`] times, a pair worth comparing, the kana asked for is in the drill. Most
    /// frequent first, each with the kana it was mixed up with.
    fn contrast_candidates(&self, state: &State, items: &[Item]) -> Vec<(String, DrillItem)> {
        state
            .progress
            .confusions()
            .into_iter()
            .filter(|(target, heard, count)| {
                *count >= NOTABLE
                    && rows::worth_contrast(target, heard, *count)
                    && state.progress.started(target)
                    && state.progress.started(heard)
                    && items.iter().any(|i| i.key == *target)
            })
            .filter_map(|(target, heard, _)| {
                let other = self.pack.kana().find(|k| k.char == heard)?;
                Some((target, kana_item(other).drill))
            })
            .collect()
    }

    /// The kana the learner has started.
    pub fn known_kana(&self) -> KnownKana {
        KnownKana::from_progress(&self.lock().progress, self.pack)
    }

    /// The learner profile as it stands.
    fn profile(&self, state: &State) -> Profile {
        Profile::build(&state.progress, self.pack, state.shapes_first)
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

    /// The items `start` hands over: the plan for `focus`, cut to the size limits.
    fn first_items(&self, state: &State, focus: Focus, row: Option<&str>) -> Vec<Item> {
        let mut items = self.items(state, focus, row);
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
        items
    }

    /// Pick up the saved drill if it is from today, has this focus (and this row, when one is
    /// asked for) and can still be graded. Returns whether it was.
    fn resume(
        &self,
        state: &mut State,
        focus: Focus,
        row: Option<&str>,
        script: Option<Script>,
    ) -> bool {
        let fits = state.saved.as_ref().is_some_and(|s| {
            s.focus == focus
                && s.date == (self.today)()
                && row.is_none_or(|r| s.row.as_deref() == Some(r))
                && script.is_none_or(|sc| {
                    s.row
                        .as_deref()
                        .map_or_else(|| s.drill.script(), |r| Some(Script::of_row(r)))
                        == Some(sc)
                })
        });
        if !fits || !self.checker.available() {
            return false;
        }
        let Some(saved) = state.saved.take() else {
            return false;
        };
        self.forget_saved_file();
        let mut drill = saved.drill;
        drill.rewind();
        state.script = saved
            .row
            .as_deref()
            .map(Script::of_row)
            .or_else(|| drill.script())
            .or(state.script);
        state.row = saved.row;
        state.drill = Some(drill);
        state.resumed = true;
        self.checker.prewarm();
        true
    }

    /// Forget the saved drill, in memory and on disk.
    fn clear_saved(&self, state: &mut State) {
        state.saved = None;
        state.paused = false;
        self.forget_saved_file();
    }

    fn forget_saved_file(&self) {
        if let Some(path) = &self.saved_path {
            Saved::remove(path);
        }
    }

    /// Keep `drill` for later, in memory and on disk.
    fn save_drill(&self, state: &mut State, drill: Drill) {
        let Some(focus) = state.focus else {
            return;
        };
        let saved = Saved {
            drill,
            focus,
            row: state.row.clone(),
            date: (self.today)(),
        };
        if let Some(path) = &self.saved_path {
            saved.store(path);
        }
        state.saved = Some(saved);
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
                return state.finished.is_some();
            }
            // Right after a set a plain "yes" asks for the next one; a clear ask ("more",
            // "another one") still does after other turns went to the model.
            return (state.next_set.is_some() && more_kind(&turn.text).is_some())
                || (state.kept_set.is_some() && more_request(&turn.text).is_some());
        };
        // A rule is only listened to: "okay" or "I understand" belongs to it, not to the model.
        if drill.stage() == Stage::Rule && is_acknowledgement(&turn.text) {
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
        let (heard, item, kana_drill) = {
            let mut state = self.lock();
            state.undo = None;
            state.heard_note = None;
            let Some(drill) = &state.drill else {
                drop(state);
                if says_it_was_right(&turn.text) {
                    return self.answer_finished_dispute();
                }
                return self.answer_more(&turn.text);
            };
            let item = drill.current().clone();
            (
                classify(&turn.text, turn.confidence, seconds(&turn.audio), &item),
                item,
                drill.is_kana(),
            )
        };
        // A rule is only listened to: there is nothing to grade, so nothing is scored.
        let rule = self
            .lock()
            .drill
            .as_ref()
            .is_some_and(|d| d.stage() == Stage::Rule);
        let scored = !rule
            && matches!(
                heard,
                Heard::Attempt | Heard::Unsure | Heard::CommandOrAttempt(_)
            );
        let limits = self.config.strictness.limits();
        let tuning = self.lock().tuning.clone();
        let check = scored
            .then(|| {
                self.checker
                    .check(&turn.audio, &item.kana, item.tones.as_deref())
            })
            .flatten()
            // Tuning is for single kana only, not for the one-mora words (木, 火) or particles.
            .map(|c| {
                if kana_drill {
                    c.tuned(&tuning, limits.margin)
                } else {
                    c
                }
            });
        let mut state = self.lock();
        let Some(drill) = state.drill.as_mut() else {
            return TurnReply::default();
        };
        // The drill may have moved on while scoring (it cannot today; be safe).
        if drill.current().key != item.key {
            return TurnReply::default();
        }
        state.undo = Some(Self::snapshot(&state));
        let Some(drill) = state.drill.as_mut() else {
            return TurnReply::default();
        };
        // A one-word command that may be a kana is an attempt if it sounded right.
        let sounds_right = check.as_ref().is_some_and(|c| {
            !matches!(c.verdict(&limits), Verdict::Sound(..) | Verdict::Unrelated)
        });
        let hide_target = drill.answer_hidden();
        let (step, attempted): (Step, bool) = match heard {
            Heard::Command(command) | Heard::CommandOrAttempt(command) if rule => {
                (drill.command(command), false)
            }
            _ if rule => (
                drill.hear_rule(turn.text.chars().any(char::is_alphanumeric)),
                false,
            ),
            Heard::Command(command) => (drill.command(command), false),
            Heard::CommandOrAttempt(_) if sounds_right => {
                (drill.attempt(check.as_ref(), &limits), true)
            }
            Heard::CommandOrAttempt(command) => (drill.command(command), false),
            Heard::Unsure => (drill.unsure(check.as_ref(), &limits), true),
            _ => (drill.attempt(check.as_ref(), &limits), true),
        };
        let heard_line = check
            .as_ref()
            .filter(|_| attempted)
            .and_then(|c| miss_line(c, &item, &limits, hide_target));
        if let Some(check) = &check {
            log_judged(&item, check, &limits, attempted);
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

    /// What a step means for the voice tuning: "I said it right" on a wrong sound eases that
    /// pair (once per pair, three pairs at most in a drill), a clean recall pass tightens it
    /// again, and a drill that goes badly offers the voice check once. `speech` is the reply,
    /// which may gain a sentence.
    fn tune(
        &self,
        state: &mut State,
        step: &Step,
        check: Option<&Check>,
        item: &DrillItem,
        speech: &mut String,
    ) {
        if let Some(pair) = &step.loosen {
            let raw = check
                .and_then(|c| c.picked.as_ref())
                .filter(|p| p.pair == *pair)
                .map(|p| p.raw);
            let result = state.tuning.dispute(pair);
            tracing::info!(pair = %pair, raw_gain = raw, result = ?result, "dispute");
            self.save_tuning(state);
            let line = match result {
                Dispute::Loosened => "I'll listen more carefully for that one.".to_owned(),
                Dispute::AtCap => {
                    format!(
                        "I can't go any easier on 「{}」. Let's practise it.",
                        item.text
                    )
                }
            };
            *speech = match speech.strip_prefix(DISPUTE_LEAD) {
                Some(rest) => format!("{DISPUTE_LEAD} {line}{rest}"),
                None => format!("{DISPUTE_LEAD} {line} {speech}"),
            };
        } else if let (Some((_, true)), Some(check), false) = (&step.record, check, step.retract)
            && check.moras.len() == 1
            && state
                .drill
                .as_ref()
                .or(state.finished.as_ref())
                .is_some_and(Drill::is_kana)
        {
            // A right recall: the rivals that came no closer than the clean limit tighten.
            let gains: Vec<(String, f64)> = check
                .rivals
                .iter()
                .map(|(_, said, gain)| (said.clone(), *gain))
                .collect();
            let before = state.tuning.clone();
            state.tuning.passed(&check.target, &gains);
            if state.tuning != before {
                self.save_tuning(state);
            }
        }
        // The check is offered once, after the second dispute or the fifth miss of a drill.
        let struggling = state
            .drill
            .as_ref()
            .or(state.finished.as_ref())
            .is_some_and(Drill::struggling);
        if struggling && !state.offered && self.checker.available() && !state.tuning.calibrated() {
            state.offered = true;
            state.offer_pending = true;
            state.offer_open = true;
            speech.push(' ');
            speech.push_str(&voicecheck::OFFER.join(" "));
        }
    }

    /// Write the voice tuning, or say why not.
    fn save_tuning(&self, state: &State) {
        if let Err(error) = state.tuning.save() {
            tracing::warn!(%error, "could not save the Japanese voice tuning");
        }
    }

    /// A kana as the voice check asks for it, to tell attempts from questions.
    fn voice_item(&self, kana: &str) -> DrillItem {
        DrillItem {
            key: kana.to_owned(),
            text: kana.to_owned(),
            kana: romaji::hiragana(kana),
            romaji: romaji::to_romaji(kana),
            meaning: None,
            hint: None,
            fresh: false,
            tones: None,
        }
    }

    /// "Forget my voice tuning": the tuning and its file go, and what a running voice check has
    /// measured so far with them (it must not write it back when it ends).
    fn answer_reset(&self) -> TurnReply {
        let (speech, card) = {
            let mut state = self.lock();
            state.undo = None;
            state.tuning.reset();
            self.save_tuning(&state);
            if let Some(voice) = state.voice.as_mut() {
                voice.forget_takes();
                (
                    format!("{} {}", voicecheck::RESET_LINE, voice.prompt()),
                    Some(voice.card()),
                )
            } else {
                match &state.drill {
                    Some(drill) => (
                        format!("{} {}", voicecheck::RESET_LINE, drill.prompt()),
                        None,
                    ),
                    None => (voicecheck::RESET_LINE.to_owned(), None),
                }
            }
        };
        TurnReply {
            speech,
            card,
            heard: None,
        }
    }

    /// "No thanks" to the offer of the voice check: the practice goes on.
    fn answer_declined(&self) -> TurnReply {
        let speech = match &self.lock().drill {
            Some(drill) => format!("{} {}", voicecheck::DECLINED_LINE, drill.prompt()),
            None => voicecheck::DECLINED_LINE.to_owned(),
        };
        TurnReply {
            speech,
            card: None,
            heard: None,
        }
    }

    /// "Stop the voice check": it ends, nothing is kept, and the drill that waited goes on.
    fn answer_voice_stop(&self) -> TurnReply {
        let mut state = self.lock();
        state.undo = Some(Self::snapshot(&state));
        let (line, card) = self.end_voice_check(&mut state);
        TurnReply {
            speech: format!("{} {line}", voicecheck::STOPPED_LINE)
                .trim_end()
                .to_owned(),
            card,
            heard: None,
        }
    }

    /// End the voice check without keeping anything: the drill that waited runs again. Returns
    /// what to say to carry on, and its card.
    fn end_voice_check(&self, state: &mut State) -> (String, Option<Card>) {
        let Some(mut voice) = state.voice.take() else {
            return (String::new(), None);
        };
        match voice.take_parked() {
            Some(mut drill) => {
                drill.rewind();
                let (line, card) = drill.resume_opening();
                state.drill = Some(drill);
                (line, Some(card))
            }
            None => (String::new(), None),
        }
    }

    /// "Voice check": begin it.
    fn answer_voice_check(&self) -> TurnReply {
        match self.start_voice_check() {
            Ok((speech, card)) => TurnReply {
                speech,
                card: Some(card),
                heard: None,
            },
            Err(why) => TurnReply {
                speech: why.to_owned(),
                card: None,
                heard: None,
            },
        }
    }

    /// Begin the voice check: practice goes on with it, a drill that was running waits. Needs
    /// the scoring model. Returns what to say and the first card.
    pub fn start_voice_check(&self) -> Result<(String, Card), &'static str> {
        if !self.checker.available() {
            return Err("The voice check needs the pronunciation model, which is not installed.");
        }
        let mut state = self.lock();
        state.undo = Some(Self::snapshot(&state));
        let started: Vec<&str> = self
            .pack
            .kana()
            .map(|k| k.char.as_str())
            .filter(|c| crate::score::ctc::moras(&crate::score::ctc::to_hiragana(c)).len() == 1)
            .filter(|c| state.progress.started(c))
            .collect();
        let takes = voicecheck::plan(&state.progress.misses(&started));
        let parked = state.drill.take().or_else(|| {
            // A voice check inside a voice check keeps the drill it was started from.
            state.voice.as_mut().and_then(VoiceCheck::take_parked)
        });
        let Some(check) = VoiceCheck::new(takes, parked) else {
            return Err("There is nothing to check yet.");
        };
        state.focus.get_or_insert(Focus::Kana);
        state.undo = None;
        state.heard_note = None;
        state.next_set = None;
        state.kept_set = None;
        state.finished = None;
        state.offer_pending = false;
        let reply = (check.prompt(), check.card());
        state.voice = Some(check);
        self.checker.prewarm();
        Ok(reply)
    }

    /// One turn of the voice check: a take is scored (numbers only, nothing is said about it),
    /// a command is run.
    fn answer_voice(&self, turn: &TurnInput) -> TurnReply {
        let item = match &self.lock().voice {
            Some(voice) => self.voice_item(voice.current()),
            None => return TurnReply::default(),
        };
        // "Next" and "pass" may be a kana (ね), but in a check they skip: no take is made of them.
        let heard = match classify(&turn.text, turn.confidence, seconds(&turn.audio), &item) {
            Heard::CommandOrAttempt(command) => Heard::Command(command),
            other => other,
        };
        let attempt = matches!(heard, Heard::Attempt | Heard::Unsure);
        let check = attempt
            .then(|| self.checker.check(&turn.audio, &item.kana, None))
            .flatten();
        let mut state = self.lock();
        state.undo = Some(Self::snapshot(&state));
        let Some(voice) = state.voice.as_mut() else {
            return TurnReply::default();
        };
        let (lead, done) = match heard {
            Heard::Command(Command::Again | Command::Slower) => (String::new(), false),
            Heard::Command(Command::Skip | Command::DontKnow) => (String::new(), voice.skip()),
            Heard::Command(Command::SaidRight) => {
                ("There's nothing to take back.".to_owned(), false)
            }
            Heard::Other => return TurnReply::default(),
            _ => match check.filter(|c| !c.unrelated && !c.heard.is_empty()) {
                Some(check) => {
                    tracing::info!(
                        kana = %item.kana,
                        rivals = %check
                            .rivals
                            .iter()
                            .map(|(_, said, gain)| format!("{said}:{gain:.1}"))
                            .collect::<Vec<_>>()
                            .join(" "),
                        "voice check take"
                    );
                    (voicecheck::GOT_IT.to_owned(), voice.record(&check))
                }
                None => match voice.unheard() {
                    None => (voicecheck::NOT_HEARD.to_owned(), false),
                    Some(done) => (voicecheck::NOT_HEARD.to_owned(), done),
                },
            },
        };
        if !done {
            let (prompt, card) = (voice.prompt(), voice.card());
            let speech = if lead.is_empty() {
                prompt
            } else {
                format!("{lead} {prompt}")
            };
            return TurnReply {
                speech,
                card: Some(card),
                heard: None,
            };
        }
        // The last take: keep the numbers, and carry on with the drill that waited.
        let Some(mut voice) = state.voice.take() else {
            return TurnReply::default();
        };
        let summary = voice.finish(&mut state.tuning);
        self.save_tuning(&state);
        let mut speech = format!("{lead} {summary}").trim().to_owned();
        let mut card = None;
        if let Some(mut drill) = voice.take_parked() {
            drill.rewind();
            let (line, drill_card) = drill.resume_opening();
            speech.push(' ');
            speech.push_str(&line);
            card = Some(drill_card);
            state.drill = Some(drill);
        }
        TurnReply {
            speech,
            card,
            heard: None,
        }
    }

    /// "Forget my voice tuning" from the tool.
    pub fn reset_tuning(&self) -> &'static str {
        let mut state = self.lock();
        state.tuning.reset();
        self.save_tuning(&state);
        voicecheck::RESET_LINE
    }

    /// One line on the voice tuning, for the tool: which sounds are eased.
    pub fn tuning_status(&self) -> String {
        let state = self.lock();
        let running = if state.voice.is_some() {
            " A voice check is running."
        } else {
            ""
        };
        format!("Voice tuning: {}.{running}", state.tuning.status())
    }

    /// Is the answer Emily listens for next one short sound? A meeting, a recall or a retry of a
    /// one-mora kana, or a take of the voice check.
    pub fn expects_short_answer(&self) -> bool {
        let state = self.lock();
        state.voice.is_some()
            || state
                .drill
                .as_ref()
                .is_some_and(Drill::expects_short_answer)
    }

    /// The whole sentences the drill says again and again, for Emily to have ready. Only with
    /// the scorer, since the drill runs only with it.
    pub fn fixed_speech(&self) -> Vec<String> {
        if !self.checker.available() {
            return Vec::new();
        }
        let mut lines: Vec<String> = Vec::new();
        for line in crate::drill::FIXED_LINES
            .iter()
            .chain(voicecheck::FIXED_LINES)
        {
            if !lines.iter().any(|l| l == line) {
                lines.push((*line).to_owned());
            }
        }
        lines
    }

    /// Save what a step of the drill found: a result (taking the last miss back first when the
    /// learner said it was right), a mix-up, a pitch slip.
    fn apply(&self, state: &mut State, step: &Step) {
        if let Some((key, correct)) = &step.record {
            if step.retract {
                self.take_back_miss(state, key);
            }
            self.note_result(state, key, *correct);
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
    fn answer_finished_dispute(&self) -> TurnReply {
        let mut state = self.lock();
        let Some(mut drill) = state.finished.take().filter(Drill::disputable) else {
            return TurnReply {
                speech: "There's nothing to take back.".to_owned(),
                card: None,
                heard: None,
            };
        };
        let step = drill.command(Command::SaidRight);
        // One more right may make it a set that was passed.
        state.set_passed = drill.passed();
        state.finished = Some(drill);
        self.apply(&mut state, &step);
        TurnReply {
            speech: step.speech,
            card: Some(step.card),
            heard: None,
        }
    }

    /// Put the progress of `key` back as it was before the miss that was recorded for it, and
    /// forget that the miss was counted.
    fn take_back_miss(&self, state: &mut State, key: &str) {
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
    fn finish_drill(&self, state: &mut State, paused: bool) {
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
                state.last_keys = drill.as_ref().map(Drill::keys).unwrap_or_default();
                state.last_day = Some((self.today)());
                state.set_passed = drill.as_ref().is_none_or(Drill::passed);
                state.next_set = state.focus.map(|focus| (focus, row));
                state.kept_set = state.next_set.clone();
                state.force_next = false;
                state.finished_pending = true;
                state.finished = drill;
            }
        }
    }

    /// After a set: "next"/"more"/"continue" start the next one, "again" or "more practice"
    /// practise the same row once more, as review. The next set is the rest of the row when it
    /// has kana left, else the first later row (in teaching order) with kana not started.
    fn answer_more(&self, said: &str) -> TurnReply {
        let (next, passed, force) = {
            let mut state = self.lock();
            let next = state.next_set.take().or_else(|| state.kept_set.take());
            state.kept_set = None;
            (
                next,
                state.set_passed,
                std::mem::take(&mut state.force_next),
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
                None if again && focus == Focus::Kana && !state.last_keys.is_empty() => {
                    (None, true, Some(state.last_keys.clone()))
                }
                None => (None, false, None),
                Some(r) if again => (Some(r), true, None),
                Some(r) if self.has_unstarted(&state, &r) => (Some(r), false, None),
                Some(r) => (self.next_row_with_new(&state, &r), false, None),
            }
        };
        let script = self.lock().script;
        let opts = Opts {
            review,
            only,
            capped: true,
            force,
            script,
        };
        let mut started = self.start_with(focus, row.as_deref(), opts);
        // "Again" on a set with nothing practised (all skipped): none of it is started, so there
        // is nothing to review: teach it as it was.
        if review && started.items.is_empty() && started.nothing_new.is_none() && !force {
            let opts = Opts {
                capped: true,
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

    /// Whether the kana row `row` still has a kana never practised.
    fn has_unstarted(&self, state: &State, row: &str) -> bool {
        self.pack
            .kana()
            .any(|k| rows::in_row(row, k) && !state.progress.started(&k.char))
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
        state.next_set = None;
        state.kept_set = None;
        state.finished = None;
        state.finished_pending = false;
        state.miss_before = undo.miss_before;
        self.clear_saved(&mut state);
        if let Some(drill) = state.drill.clone() {
            self.save_drill(&mut state, drill);
        }
        self.persist(&state);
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
        state.next_set = None;
        state.kept_set = None;
        state.finished = None;
        state.force_next = false;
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
        state.next_set = None;
        state.kept_set = None;
        state.finished = None;
        self.clear_saved(&mut state);
        if state.drill.take().is_none() {
            return "No drill was running.".to_owned();
        }
        format!(
            "Drill stopped; practice is still on. {} done, {} correct.",
            state.done, state.correct
        )
    }

    /// The model put `shown` on the card. A drill that runs is not touched: it goes on grading
    /// against its own item, and the answer to a side question is only an aside. Returns the
    /// drill's prompt then, for the model to say after its answer. With no drill, `shown` is what
    /// the next unclaimed turn is graded against.
    pub fn shown(&self, shown: Shown) -> Option<String> {
        let mut state = self.lock();
        state.undo = None;
        state.heard_note = None;
        state.next_set = None;
        state.paused = false;
        if let Some(drill) = &state.drill {
            return Some(drill.prompt());
        }
        // The model teaches something of its own now: "more" no longer means the old set.
        state.kept_set = None;
        state.finished_pending = false;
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
            state.next_set = None;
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
        let check = if self.pack.is_kana(&shown.text) {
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

    /// Record how an attempt at `text` went, save the progress, and return the next item, if
    /// any. Pack words are recorded under their written form, so the model may pass the reading.
    pub fn record(&self, text: &str, correct: bool) -> Option<Item> {
        // A kana character is recorded as itself (え is also the reading of 絵).
        let key = if self.pack.is_kana(text) {
            text.to_owned()
        } else {
            self.pack
                .find(text)
                .map_or_else(|| text.to_owned(), |v| v.word.clone())
        };
        let mut state = self.lock();
        state.undo = None;
        state.next_set = None;
        state.kept_set = None;
        state.finished_pending = false;
        self.note_result(&mut state, &key, correct);
        let focus = state.focus.unwrap_or(Focus::Words);
        self.items(&state, focus, state.row.as_deref())
            .into_iter()
            .next()
    }

    /// Save one result and count it in today's session.
    fn note_result(&self, state: &mut State, key: &str, correct: bool) {
        if !correct {
            state.miss_before = Some((key.to_owned(), state.progress.snapshot(key)));
        }
        state.progress.record(key, correct, (self.today)());
        self.persist(state);
        state.done += 1;
        state.weak.retain(|w| w != key);
        if correct {
            state.correct += 1;
        } else {
            state.weak.push(key.to_owned());
        }
    }

    /// What to practise now for `focus`: due items, then new ones. `row` only matters for kana.
    fn items(&self, state: &State, focus: Focus, row: Option<&str>) -> Vec<Item> {
        let today = (self.today)();
        let new_per_day = self.config.new_per_day as usize;
        match focus {
            Focus::Words | Focus::Conversation | Focus::Phrases => {
                let universe = self.readable_vocab(state, focus);
                let keys: Vec<&str> = universe.iter().map(|v| v.word.as_str()).collect();
                state
                    .progress
                    .plan(today, new_per_day, &keys)
                    .iter()
                    .filter_map(|key| universe.iter().find(|v| v.word == *key).copied())
                    .map(vocab_item)
                    .collect()
            }
            Focus::Kana => match (&state.only, row) {
                (Some(keys), _) => keys
                    .iter()
                    .filter_map(|key| self.pack.kana().find(|k| k.char == *key))
                    .map(kana_item)
                    .collect(),
                (None, Some(row)) => self.row_items(state, row),
                (None, None) => self.next_row_items(state),
            },
        }
    }

    /// The vocabulary the learner can read: entries whose reading uses only kana they have
    /// started, in teaching order, but the ones written in such kana (あさ, いえ) first.
    fn readable_vocab(&self, state: &State, focus: Focus) -> Vec<&'static Vocab> {
        let known = KnownKana::from_progress(&state.progress, self.pack);
        let phrases = focus == Focus::Phrases;
        let mut universe: Vec<&'static Vocab> = self
            .pack
            .path()
            .filter(|v| {
                (!phrases || v.pos == "expression")
                    && (!state.shapes_first || known.reads(&v.reading))
            })
            .collect();
        // A stable sort: the teaching order stays inside each half.
        universe.sort_by_key(|v| !known.reads(&v.word));
        universe
    }

    /// The kana whose confusion the next kana lesson should contrast, if one is notable: the
    /// most frequent mix-up of a pair worth comparing, whose kana has been started.
    fn top_contrast(&self, state: &State) -> Option<String> {
        state
            .progress
            .confusions()
            .into_iter()
            .find(|(target, heard, count)| {
                *count >= NOTABLE
                    && rows::worth_contrast(target, heard, *count)
                    && state.progress.started(target)
                    && state.progress.started(heard)
                    && self.pack.is_kana(heard)
            })
            .map(|(target, _, _)| target)
    }

    /// How many new kana may still be started today when the learner named no row: `new_per_day`
    /// for the whole day, kana first practised today counted ([`usize::MAX`] when not held).
    fn new_kana_room(&self, state: &State) -> usize {
        if state.capped {
            self.kana_room_today(state)
        } else {
            usize::MAX
        }
    }

    /// How many new kana `new_per_day` still allows today, whatever way the drill was asked for
    /// (a set that ends offers its next set only when this is more than it started itself).
    fn kana_room_today(&self, state: &State) -> usize {
        let chars: Vec<&str> = self.pack.kana().map(|k| k.char.as_str()).collect();
        (self.config.new_per_day as usize)
            .saturating_sub(state.progress.started_on((self.today)(), &chars))
    }

    /// Kana with no row asked for: what is due, then the kana of the top confusion (so a
    /// contrast follows), then the first unstarted row (cut to fit), then whole rows while they
    /// fit.
    fn next_row_items(&self, state: &State) -> Vec<Item> {
        let today = (self.today)();
        // Hiragana come first, then katakana; a script asked for leaves the other one out.
        let kana: Vec<_> = self
            .pack
            .kana()
            .filter(|k| {
                state
                    .script
                    .is_none_or(|script| script == Script::of_kana(k))
            })
            .collect();
        let chars: Vec<&str> = kana.iter().map(|k| k.char.as_str()).collect();
        let mut keys = state.progress.plan(today, 0, &chars);
        if let Some(target) = self.top_contrast(state)
            && !keys.contains(&target)
            && keys.len() < MAX_START_ITEMS
        {
            keys.push(target);
        }
        let mut rows: Vec<(String, Vec<&str>)> = Vec::new();
        for k in kana.iter().filter(|k| !state.progress.started(&k.char)) {
            let group = rows::group_of(k);
            match rows.last_mut() {
                Some((row, chars)) if *row == group => chars.push(&k.char),
                _ => rows.push((group, vec![&k.char])),
            }
        }
        let mut first = true;
        let mut allowed = self.new_kana_room(state);
        for (_, chars) in rows {
            let room = MAX_START_ITEMS.saturating_sub(keys.len()).min(allowed);
            if room == 0 || (!first && chars.len() > room) {
                break;
            }
            let take: Vec<&str> = chars.into_iter().take(room).collect();
            allowed = allowed.saturating_sub(take.len());
            keys.extend(take.into_iter().map(str::to_owned));
            first = false;
        }
        keys.iter()
            .filter_map(|key| kana.iter().find(|k| k.char == *key))
            .map(|k| kana_item(k))
            .collect()
    }

    /// Kana of the row `row`: a few due reviews first, then the row's unstarted kana. A row
    /// that is fully started is practised as review: its due kana first, then the rest.
    fn row_items(&self, state: &State, row: &str) -> Vec<Item> {
        let today = (self.today)();
        let all: Vec<&Kana> = self.pack.kana().collect();
        // The due reviews that come first are of the row's own script.
        let script = Script::of_row(row);
        let chars: Vec<&str> = all
            .iter()
            .filter(|k| Script::of_kana(k) == script)
            .map(|k| k.char.as_str())
            .collect();
        let in_row: Vec<&str> = all
            .iter()
            .filter(|k| rows::in_row(row, k) && (!state.review || state.progress.started(&k.char)))
            .map(|k| k.char.as_str())
            .collect();
        let mut keys: Vec<String> = state.progress.plan(today, 0, &chars);
        keys.truncate(MAX_ROW_REVIEWS);
        let new: Vec<&str> = in_row
            .iter()
            .copied()
            .filter(|c| !state.progress.started(c))
            .collect();
        if new.is_empty() {
            // Nothing new in the row: its due kana first, then the others, as review.
            let mut review: Vec<String> = state.progress.plan(today, 0, &in_row);
            review.extend(in_row.iter().map(|c| (*c).to_owned()));
            keys = review;
        } else {
            // Only as many new kana as the day allows; the rest of the row waits.
            let room = self.new_kana_room(state);
            keys.extend(new.iter().take(room).map(|c| (*c).to_owned()));
        }
        let mut seen = std::collections::HashSet::new();
        keys.retain(|k| seen.insert(k.clone()));
        keys.iter()
            .filter_map(|key| all.iter().find(|k| k.char == *key).copied())
            .map(kana_item)
            .collect()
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
        for kana in self.pack.hiragana() {
            state.progress.know_for_tests(&kana.char);
        }
    }

    /// The saved entry for `key` (tests).
    #[cfg(test)]
    pub(crate) fn entry(&self, key: &str) -> Option<crate::progress::Entry> {
        self.lock().progress.get(key).cloned()
    }

    /// Record an answer as if it had been given today (tests).
    #[cfg(test)]
    pub(crate) fn answer_for_tests(&self, key: &str, correct: bool) {
        let today = (self.today)();
        self.lock().progress.record(key, correct, today);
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
        let due = state.progress.due_count(today);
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
            if state.kept_set.is_some() && std::mem::take(&mut state.finished_pending) {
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
        let drilling = {
            let state = self.lock();
            state.drill.is_some() || state.voice.is_some()
        };
        self.is_on().then(|| ListenPolicy {
            languages: Some(vec!["en".to_owned(), "ja".to_owned()]),
            min_end_silence_ms: Some(self.config.pause_ms),
            audio_graded: drilling.then_some(true),
            min_follow_up_secs: Some(FOLLOW_UP_SECS),
            keep_doubtful: Some(true),
            nudge: Some(if drilling { NUDGE } else { PLAIN_NUDGE }.to_owned()),
            vocabulary: STT_TERMS.iter().map(|t| (*t).to_owned()).collect(),
        })
    }
}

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
        meaning: None,
        hint: None,
        fresh: false,
        tones: None,
    }
}

/// What the model is told after the voice check was offered.
const OFFER_NOTE: &str = " The voice check was offered. If the learner agrees, call japanese \
    tuning mode=calibrate; if not, carry on.";

/// The start of Emily's reply to "I said it right" on a miss.
const DISPUTE_LEAD: &str = "Okay, counted as right.";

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
    let (rival, raw, extra) = check.picked.as_ref().map_or(("", 0.0, 0.0), |p| {
        (
            p.pair.split_once('>').map_or("", |(_, said)| said),
            p.raw,
            p.extra,
        )
    });
    tracing::info!(
        kana = %item.kana,
        rival,
        raw_gain = (raw * 10.0).round() / 10.0,
        adjusted_gain = ((raw - extra) * 10.0).round() / 10.0,
        margin = limits.margin,
        verdict,
        attempted,
        "attempt judged"
    );
}

/// What is said when nothing is on the card to wait for.
const PLAIN_NUDGE: &str = "Take your time.";

/// How many user turns after the rules were sent they go out again.
pub const RULES_AGAIN_AFTER: u64 = 12;

/// What the model is told after a drill ended and the learner may ask for more.
const FINISHED_NOTE: &str = " The drill ended. If they ask for more or another, call japanese \
    start (it runs a drill that grades by itself); do not make up exercises or scores.";

/// What the model is told after a drill was paused.
const PAUSED_NOTE: &str = " The drill was paused because the learner seemed to be doing \
    something else. Ask what they want; japanese start with the same focus resumes it.";

/// The follow-up window while practising: a learner looks at the kana and thinks, and a short
/// window ended the conversation.
const FOLLOW_UP_SECS: u32 = 30;

/// The longest turn that can ask for "more" after a set.
const MAX_MORE_SECS: f32 = 3.0;

/// What to show as the user's words for a missed attempt: `heard: ka · target: ga`. Only a wrong
/// sound, a wrong length or audio that was no attempt: a right attempt keeps the transcript.
fn miss_line(
    check: &Check,
    item: &DrillItem,
    limits: &Limits,
    hide_target: bool,
) -> Option<String> {
    if check.heard.is_empty()
        || !matches!(
            check.verdict(limits),
            Verdict::Sound(..) | Verdict::Length(..) | Verdict::Unrelated
        )
    {
        return None;
    }
    let heard = romaji::to_romaji(&check.heard);
    let target = romaji::to_romaji(&item.kana);
    // A recall has not shown the answer yet: do not give it away.
    (!heard.trim().is_empty()).then(|| {
        if hide_target {
            format!("heard: {heard}")
        } else {
            format!("heard: {heard} · target: {target}")
        }
    })
}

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

/// Seconds of 16 kHz audio.
fn seconds(audio: &[f32]) -> f32 {
    audio.len() as f32 / 16_000.0
}
