//! Schedules: things Emily does later or on repeat ("every weekday at 8 brief me", "at 6 pm
//! remind me to review Japanese"), and the bookkeeping for the check-ins she starts herself.
//!
//! The [`ScheduleRegistry`] is built like the timer registry: it is owned by the app's runtime,
//! saved atomically in `schedules.json`, re-reads the wall clock at least every 30 seconds (the
//! computer may sleep through a schedule) and reports to one listener, the orchestrator, as
//! [`ScheduleEvent`]s. What happens then (speaking, notifying, running the AI) is the app's job;
//! [`runner`] runs an `ask` schedule's request.
//!
//! Missed runs: all the occurrences missed while Emily was not running collapse into one.
//! `next_due` is moved on and saved *before* the event is delivered, so a crash right after
//! never fires the same occurrence twice.

pub mod checkin;
pub mod recur;
pub mod runner;
pub mod tool;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc::UnboundedSender};

pub use checkin::CheckinState;
pub use recur::{Recurrence, Zone};

/// Most schedules at once.
pub const MAX_SCHEDULES: usize = 20;
/// Longest title, in characters.
pub const MAX_TITLE_CHARS: usize = 60;
/// Longest text to say, notify or ask, in characters.
pub const MAX_TEXT_CHARS: usize = 500;
/// A one-time schedule may be set this far ahead.
pub const MAX_ONCE_AHEAD: chrono::Duration = chrono::Duration::days(366);
/// An occurrence at most this late counts as on time (the computer may have just woken up).
pub const ON_TIME_GRACE: chrono::Duration = chrono::Duration::minutes(10);
/// A recurring schedule that was missed is still delivered, once, up to this late.
pub const CATCH_UP_LIMIT: chrono::Duration = chrono::Duration::hours(4);
/// A one-time schedule that was missed is still delivered up to this late.
pub const ONCE_CATCH_UP_LIMIT: chrono::Duration = chrono::Duration::hours(24);
/// How long a note about what Emily said unprompted stays on the user's next messages.
pub const SAID_NOTE_TTL: chrono::Duration = chrono::Duration::minutes(5);
/// The loop re-reads the clock at least this often.
const MAX_SLEEP: Duration = Duration::from_secs(30);
/// Events kept for delivery while nobody listens.
const MAX_BACKLOG: usize = 16;
/// File name inside the data directory.
pub const FILE_NAME: &str = "schedules.json";

/// What a schedule does when it comes due.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Payload {
    /// Say this aloud (and post it as a notification). Costs no tokens.
    Say {
        /// The sentence.
        text: String,
    },
    /// Post this as a notification only, silently. Costs no tokens.
    Notify {
        /// The text.
        text: String,
    },
    /// Run this request with the AI and its tools, then say what it found.
    Ask {
        /// The request.
        prompt: String,
    },
}

impl Payload {
    /// "say", "notify" or "ask".
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Say { .. } => "say",
            Self::Notify { .. } => "notify",
            Self::Ask { .. } => "ask",
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Say { text } | Self::Notify { text } => text,
            Self::Ask { prompt } => prompt,
        }
    }
}

/// What to do about a run missed while Emily was not running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Missed {
    /// Deliver it once, late ("Earlier, at 8:00: ..."), when not too late.
    #[default]
    CatchUp,
    /// Drop it.
    Skip,
}

/// One schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    /// Unique number.
    pub id: u64,
    /// Its name ("calendar brief").
    pub title: String,
    /// When.
    pub when: Recurrence,
    /// What it does.
    pub run: Payload,
    /// What to do about a missed run.
    pub missed: Missed,
    /// Switched off schedules never fire.
    pub enabled: bool,
    /// The next occurrence (`None` only while disabled or finished).
    #[serde(default)]
    pub next_due: Option<DateTime<Utc>>,
    /// When it last came due.
    #[serde(default)]
    pub last_run: Option<DateTime<Utc>>,
    /// When it was made.
    pub created: DateTime<Utc>,
}

/// A schedule to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSchedule {
    /// Its name.
    pub title: String,
    /// When.
    pub when: Recurrence,
    /// What it does.
    pub run: Payload,
    /// Missed runs; `None` = the default for `when` (`Every` skips, the rest catch up).
    pub missed: Option<Missed>,
}

/// A schedule came due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    /// The schedule's number.
    pub id: u64,
    /// Its name.
    pub title: String,
    /// What to do.
    pub run: Payload,
    /// The occurrence this is for.
    pub scheduled: DateTime<Utc>,
    /// It is being delivered late (a catch-up): say when it was meant.
    pub late: bool,
    /// It happens again (so a run that cannot be delivered is skipped, not retried).
    pub repeats: bool,
    /// It repeats every so many minutes: its night occurrences are not a time the user chose.
    pub frequent: bool,
}

impl Due {
    /// "Earlier, at 8:00 AM:" for a late delivery, else `None`.
    pub fn prefix(&self, zone: &Zone) -> Option<String> {
        self.late.then(|| {
            format!(
                "Earlier, at {}:",
                recur::clock(zone.local(self.scheduled).time())
            )
        })
    }

    /// The text to say or notify: the schedule's own words, with the late prefix. `None` for an
    /// `ask`, which has no text yet.
    pub fn text(&self, zone: &Zone) -> Option<String> {
        let text = match &self.run {
            Payload::Say { text } | Payload::Notify { text } => text,
            Payload::Ask { .. } => return None,
        };
        Some(match self.prefix(zone) {
            Some(prefix) => format!("{prefix} {text}"),
            None => text.clone(),
        })
    }
}

/// What the registry tells its listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleEvent {
    /// A schedule came due.
    Due(Due),
    /// An occurrence was missed while Emily was not running and is too old (or set to be
    /// skipped): tell the user in a notification only.
    Skipped {
        /// The schedule's name.
        title: String,
        /// The occurrence.
        scheduled: DateTime<Utc>,
    },
    /// The set of schedules changed: re-read [`ScheduleRegistry::list`].
    Changed,
}

/// "I missed your "calendar brief" schedule at 8:00 AM while I was not running."
pub fn skipped_text(title: &str, scheduled: DateTime<Utc>, zone: &Zone) -> String {
    format!(
        "I missed your \"{title}\" schedule at {} while I was not running.",
        recur::clock(zone.local(scheduled).time())
    )
}

/// What Emily said on her own, so the model knows what "stop that" means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaidNote {
    /// "schedule" or "checkin".
    pub source: &'static str,
    /// The schedule's id, or the check-in kind.
    pub id: String,
    /// The schedule's title (or a short name for the check-in).
    pub title: String,
    /// More the model needs to act on a "yes, do it" (what needs the user's OK).
    pub extra: Option<String>,
}

/// How many tokens `ask` runs used on one day.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenDay {
    /// The local day.
    #[serde(default)]
    pub date: Option<NaiveDate>,
    /// Tokens used that day.
    #[serde(default)]
    pub tokens: u64,
    /// The user was told the budget is used up.
    #[serde(default)]
    pub told: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Meta {
    #[serde(default)]
    muted_checkins: BTreeSet<String>,
    #[serde(default)]
    checkins: CheckinState,
    #[serde(default)]
    tokens: TokenDay,
}

/// Where "now" comes from. Production reads the wall clock; tests derive it from tokio's
/// (pausable) clock.
#[derive(Clone, Copy)]
enum Clock {
    Wall,
    #[cfg(test)]
    Tokio {
        wall: DateTime<Utc>,
        at: tokio::time::Instant,
    },
}

impl Clock {
    fn now(self) -> DateTime<Utc> {
        match self {
            Self::Wall => Utc::now(),
            #[cfg(test)]
            Self::Tokio { wall, at } => {
                wall + chrono::Duration::from_std(at.elapsed()).unwrap_or_default()
            }
        }
    }
}

#[derive(Default)]
struct State {
    schedules: Vec<Schedule>,
    next_id: u64,
    meta: Meta,
    listener: Option<UnboundedSender<ScheduleEvent>>,
    backlog: Vec<ScheduleEvent>,
    running: bool,
    said: Option<(SaidNote, DateTime<Utc>)>,
}

struct Inner {
    state: Mutex<State>,
    wake: Arc<Notify>,
    path: Option<PathBuf>,
    clock: Clock,
    zone: Zone,
}

#[derive(Serialize, Deserialize, Default)]
struct FileData {
    #[serde(default)]
    schedules: Vec<Schedule>,
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    meta: Meta,
}

/// The shared set of schedules. Cheap to clone; all clones are the same registry.
#[derive(Clone)]
pub struct ScheduleRegistry(Arc<Inner>);

impl Default for ScheduleRegistry {
    fn default() -> Self {
        Self::in_memory()
    }
}

/// How a lookup by title or number went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Exactly this one.
    One(Schedule),
    /// Several match: nothing was chosen.
    Many(Vec<Schedule>),
    /// None matches.
    None,
}

/// What `change` may change on a schedule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Patch {
    /// Switch on or off.
    pub enabled: Option<bool>,
    /// Missed-run behaviour.
    pub missed: Option<Missed>,
    /// A new time.
    pub when: Option<Recurrence>,
}

impl ScheduleRegistry {
    /// A registry that is not saved anywhere (one-shot commands, tests).
    pub fn in_memory() -> Self {
        Self::build(None, Clock::Wall, Zone::LOCAL)
    }

    /// A registry saved in `path`: loaded now, rewritten on every change. Starts the firing
    /// task, so call it inside a tokio runtime.
    pub fn open(path: PathBuf) -> Self {
        let reg = Self::build(Some(path), Clock::Wall, Zone::LOCAL);
        reg.load();
        reg.ensure_running();
        reg
    }

    /// The default location: `<data_dir>/schedules.json`.
    pub fn default_path() -> Option<PathBuf> {
        emily_core::paths::data_dir()
            .ok()
            .map(|d| d.join(FILE_NAME))
    }

    fn build(path: Option<PathBuf>, clock: Clock, zone: Zone) -> Self {
        Self(Arc::new(Inner {
            state: Mutex::new(State::default()),
            wake: Arc::new(Notify::new()),
            path,
            clock,
            zone,
        }))
    }

    /// Test constructor: time follows tokio's clock (use `start_paused`), starting at `start`,
    /// in `zone`. With a path the file is loaded; the firing task starts either way.
    #[cfg(test)]
    pub(crate) fn for_test(path: Option<PathBuf>, start: DateTime<Utc>, zone: Zone) -> Self {
        let reg = Self::build(
            path,
            Clock::Tokio {
                wall: start,
                at: tokio::time::Instant::now(),
            },
            zone,
        );
        reg.load();
        reg.ensure_running();
        reg
    }

    /// Will a schedule made in this registry actually run? Only when it is saved on disk or
    /// someone listens (see `TimerRegistry::rings`).
    pub fn rings(&self) -> bool {
        self.0.path.is_some() || self.state().listener.is_some()
    }

    /// The current time as this registry sees it.
    pub fn now(&self) -> DateTime<Utc> {
        self.0.clock.now()
    }

    /// The time zone schedules are in.
    pub fn zone(&self) -> Zone {
        self.0.zone
    }

    /// Today's local date.
    pub fn today(&self) -> NaiveDate {
        self.0.zone.local(self.now()).date()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Receive [`ScheduleEvent`]s from now on (replacing any earlier listener). Events that
    /// happened while nobody listened are delivered first.
    pub fn set_listener(&self, tx: UnboundedSender<ScheduleEvent>) {
        let mut state = self.state();
        for event in std::mem::take(&mut state.backlog) {
            let _ = tx.send(event);
        }
        state.listener = Some(tx);
    }

    /// The schedules, in the order they were made.
    pub fn list(&self) -> Vec<Schedule> {
        self.state().schedules.clone()
    }

    /// Find a schedule by number, or by title (case-insensitive; an exact match wins over a
    /// partial one).
    pub fn find(&self, id: Option<u64>, title: Option<&str>) -> Found {
        let state = self.state();
        if let Some(id) = id {
            return state
                .schedules
                .iter()
                .find(|s| s.id == id)
                .map_or(Found::None, |s| Found::One(s.clone()));
        }
        let Some(title) = title
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
        else {
            return match state.schedules.as_slice() {
                [] => Found::None,
                [one] => Found::One(one.clone()),
                many => Found::Many(many.to_vec()),
            };
        };
        let exact: Vec<&Schedule> = state
            .schedules
            .iter()
            .filter(|s| s.title.to_lowercase() == title)
            .collect();
        let found: Vec<&Schedule> = if exact.is_empty() {
            state
                .schedules
                .iter()
                .filter(|s| {
                    let own = s.title.to_lowercase();
                    own.contains(&title) || title.contains(&own)
                })
                .collect()
        } else {
            exact
        };
        match found.as_slice() {
            [] => Found::None,
            [one] => Found::One((*one).clone()),
            many => Found::Many(many.iter().map(|s| (*s).clone()).collect()),
        }
    }

    /// Check a new schedule without adding it (so a question to the user can be built from a
    /// request that is known to work). Returns the first occurrence.
    pub fn check(&self, new: &NewSchedule) -> Result<DateTime<Utc>, String> {
        let now = self.now();
        let title = new.title.trim();
        if title.is_empty() {
            return Err("give the schedule a short title".into());
        }
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(format!(
                "the title is too long (at most {MAX_TITLE_CHARS} characters)"
            ));
        }
        let text = new.run.text().trim();
        if text.is_empty() {
            return Err("the text to say, notify or ask is empty".into());
        }
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(format!(
                "the text is too long (at most {MAX_TEXT_CHARS} characters)"
            ));
        }
        if !new.when.is_valid() {
            return Err("that time is not valid (repeats are at least every 15 minutes)".into());
        }
        if let Recurrence::Once { at } = &new.when
            && *at > now + MAX_ONCE_AHEAD
        {
            return Err("too far ahead: a one-time schedule goes up to a year".into());
        }
        if self.state().schedules.len() >= MAX_SCHEDULES {
            return Err(format!(
                "{MAX_SCHEDULES} schedules already exist; remove one first"
            ));
        }
        new.when
            .next_after(now, &self.0.zone)
            .ok_or_else(|| "that time is already past".to_owned())
    }

    /// Add a schedule.
    pub fn add(&self, new: NewSchedule) -> Result<Schedule, String> {
        let next = self.check(&new)?;
        let now = self.now();
        let schedule = {
            let mut state = self.state();
            // `check` ran without the lock held; look again.
            if state.schedules.len() >= MAX_SCHEDULES {
                return Err(format!(
                    "{MAX_SCHEDULES} schedules already exist; remove one first"
                ));
            }
            state.next_id += 1;
            let missed = new.missed.unwrap_or(match new.when {
                Recurrence::Every { .. } => Missed::Skip,
                _ => Missed::CatchUp,
            });
            let schedule = Schedule {
                id: state.next_id,
                title: new.title.trim().to_owned(),
                when: new.when,
                run: new.run,
                missed,
                enabled: true,
                next_due: Some(next),
                last_run: None,
                created: now,
            };
            state.schedules.push(schedule.clone());
            self.save(&state);
            notify(&state, ScheduleEvent::Changed);
            schedule
        };
        self.ensure_running();
        self.0.wake.notify_one();
        Ok(schedule)
    }

    /// Change a schedule.
    pub fn change(&self, id: u64, patch: Patch) -> Result<Schedule, String> {
        let now = self.now();
        let schedule = {
            let mut state = self.state();
            let zone = self.0.zone;
            let s = state
                .schedules
                .iter_mut()
                .find(|s| s.id == id)
                .ok_or_else(|| "no such schedule".to_owned())?;
            if let Some(when) = patch.when {
                if !when.is_valid() {
                    return Err("that time is not valid".into());
                }
                if when.next_after(now, &zone).is_none() {
                    return Err("that time is already past".into());
                }
                s.when = when;
                s.next_due = s.when.next_after(now, &zone);
            }
            if let Some(missed) = patch.missed {
                s.missed = missed;
            }
            if let Some(enabled) = patch.enabled {
                // Switched back on: from now, never a catch-up for the time it was off.
                if enabled && !s.enabled {
                    s.next_due = s.when.next_after(now, &zone);
                }
                s.enabled = enabled;
            }
            let s = s.clone();
            self.save(&state);
            notify(&state, ScheduleEvent::Changed);
            s
        };
        self.0.wake.notify_one();
        Ok(schedule)
    }

    /// Remove a schedule.
    pub fn remove(&self, id: u64) -> Option<Schedule> {
        let mut state = self.state();
        let at = state.schedules.iter().position(|s| s.id == id)?;
        let removed = state.schedules.remove(at);
        self.save(&state);
        notify(&state, ScheduleEvent::Changed);
        drop(state);
        self.0.wake.notify_one();
        Some(removed)
    }

    // ---- check-ins, token budget, what Emily said ---------------------------------------------

    /// The check-in kinds the user said to stop.
    pub fn muted_checkins(&self) -> Vec<String> {
        self.state().meta.muted_checkins.iter().cloned().collect()
    }

    /// Whether the user muted this check-in kind.
    pub fn is_muted(&self, kind: &str) -> bool {
        self.state().meta.muted_checkins.contains(kind)
    }

    /// Mute (or allow again) a check-in kind. Saved.
    pub fn set_checkin_muted(&self, kind: &str, muted: bool) {
        let mut state = self.state();
        let changed = if muted {
            state.meta.muted_checkins.insert(kind.to_owned())
        } else {
            state.meta.muted_checkins.remove(kind)
        };
        if changed {
            self.save(&state);
        }
    }

    /// Read or change the check-in history; saved after `f`.
    pub fn with_checkins<R>(&self, f: impl FnOnce(&mut CheckinState) -> R) -> R {
        let mut state = self.state();
        let out = f(&mut state.meta.checkins);
        self.save(&state);
        out
    }

    /// May a check-in of `kind` be spoken now (the daily limit, the gap since the last one, the
    /// kind's own interval)? Reads only; nothing is saved.
    pub fn checkin_allowed(&self, kind: &str, max_per_day: u32) -> Result<(), checkin::Refused> {
        let (now, today) = (self.now(), self.today());
        self.state()
            .meta
            .checkins
            .allowed(kind, now, today, max_per_day)
    }

    /// A check-in of `kind` was spoken (or posted, when it could not be spoken).
    pub fn checkin_spoke(&self, kind: &str) {
        let (now, today) = (self.now(), self.today());
        self.with_checkins(|s| s.spoke(kind, now, today));
    }

    /// The reason for `kind` is gone: its next appearance may be spoken at once. Saves only
    /// when something changed.
    pub fn rearm_checkin(&self, kind: &str) {
        let mut state = self.state();
        let armed = state
            .meta
            .checkins
            .kinds
            .get(kind)
            .is_some_and(|k| k.last_day.is_some());
        if armed {
            state.meta.checkins.rearm(kind);
            self.save(&state);
        }
    }

    /// Tokens `ask` runs used today.
    pub fn tokens_today(&self) -> u64 {
        let today = self.today();
        let state = self.state();
        match state.meta.tokens.date {
            Some(d) if d == today => state.meta.tokens.tokens,
            _ => 0,
        }
    }

    /// Count tokens an `ask` run used.
    pub fn add_tokens(&self, tokens: u64) {
        let today = self.today();
        let mut state = self.state();
        let day = &mut state.meta.tokens;
        if day.date != Some(today) {
            *day = TokenDay {
                date: Some(today),
                ..TokenDay::default()
            };
        }
        day.tokens = day.tokens.saturating_add(tokens);
        self.save(&state);
    }

    /// The first time today this is called after the budget ran out returns `true` (to tell the
    /// user once); later calls the same day return `false`.
    pub fn tell_over_budget_once(&self) -> bool {
        let today = self.today();
        let mut state = self.state();
        let day = &mut state.meta.tokens;
        if day.date != Some(today) {
            *day = TokenDay {
                date: Some(today),
                ..TokenDay::default()
            };
        }
        if day.told {
            return false;
        }
        day.told = true;
        self.save(&state);
        true
    }

    /// Remember what Emily just said on her own (for [`ScheduleRegistry::said_note`]).
    pub fn note_said(&self, note: SaidNote) {
        let now = self.now();
        self.state().said = Some((note, now));
    }

    /// A note for the model's next message, for [`SAID_NOTE_TTL`] after Emily spoke unprompted:
    /// what she said, and how to stop it. Built from short, sanitised pieces.
    pub fn said_note(&self) -> Option<String> {
        let now = self.now();
        let state = self.state();
        let (note, at) = state.said.as_ref()?;
        if now - *at > SAID_NOTE_TTL {
            return None;
        }
        let clean = |s: &str, max: usize| -> String {
            s.chars()
                .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '"'))
                .take(max)
                .collect()
        };
        let how = if note.source == "schedule" {
            format!(
                "To stop it: schedule with action remove or change (id {}, enabled false).",
                clean(&note.id, 12)
            )
        } else {
            format!(
                "To stop it: schedule with action change, checkin {}, enabled false.",
                clean(&note.id, 20)
            )
        };
        let extra = note
            .extra
            .as_deref()
            .map(|e| format!(" {}", clean(e, 300)))
            .unwrap_or_default();
        Some(format!(
            "Emily just said this on her own: {} \"{}\" ({}).{extra} {how}",
            note.source,
            clean(&note.title, MAX_TITLE_CHARS),
            clean(&note.id, 20),
        ))
    }

    // ---- loading, saving, firing --------------------------------------------------------------

    fn load(&self) {
        let Some(path) = &self.0.path else { return };
        let data: FileData = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                // Keep it: the next save would otherwise overwrite the user's schedules.
                let bad = path.with_extension("json.bad");
                match std::fs::rename(path, &bad) {
                    Ok(()) => tracing::warn!(
                        "unreadable {} ({e}); kept as {} and starting empty",
                        path.display(),
                        bad.display()
                    ),
                    Err(rename) => tracing::warn!(
                        "unreadable {} ({e}) and could not keep it: {rename}",
                        path.display()
                    ),
                }
                FileData::default()
            }),
            Err(_) => FileData::default(),
        };
        let now = self.now();
        let mut state = self.state();
        state.next_id = data
            .next_id
            .max(data.schedules.iter().map(|s| s.id).max().unwrap_or(0));
        state.meta = data.meta;
        for mut s in data.schedules.into_iter().take(MAX_SCHEDULES) {
            if !s.when.is_valid() {
                tracing::warn!(id = s.id, "dropping a schedule with an invalid time");
                continue;
            }
            if s.enabled && s.next_due.is_none() {
                s.next_due = s.when.next_after(now, &self.0.zone);
            }
            state.schedules.push(s);
        }
    }

    /// Write the file atomically (temp file, then rename). Failures are logged: a schedule that
    /// cannot be saved still runs this time.
    fn save(&self, state: &State) {
        let Some(path) = &self.0.path else { return };
        let data = FileData {
            schedules: state.schedules.clone(),
            next_id: state.next_id,
            meta: state.meta.clone(),
        };
        if let Err(e) = write_atomic(path, &data) {
            tracing::warn!("could not save schedules to {}: {e}", path.display());
        }
    }

    /// Fire everything due; returns how long until the next one (capped), or `None` when no
    /// schedule is waiting.
    fn tick(&self) -> Option<Duration> {
        let now = self.now();
        let zone = self.0.zone;
        let mut state = self.state();
        let mut events = Vec::new();
        for s in &mut state.schedules {
            if !s.enabled {
                continue;
            }
            let Some(due) = s.next_due else { continue };
            if due > now {
                continue;
            }
            // Several missed occurrences collapse into the latest; the next one is after now.
            let scheduled = s.when.latest_due(due, now, &zone);
            s.next_due = s.when.next_after(now, &zone);
            s.last_run = Some(now);
            if s.next_due.is_none() && s.when.repeats() {
                s.enabled = false;
            }
            let Some(scheduled) = scheduled else {
                events.push(ScheduleEvent::Skipped {
                    title: s.title.clone(),
                    scheduled: due,
                });
                continue;
            };
            let late = now - scheduled;
            let due_event = |late_flag: bool| {
                ScheduleEvent::Due(Due {
                    id: s.id,
                    title: s.title.clone(),
                    run: s.run.clone(),
                    scheduled,
                    late: late_flag,
                    repeats: s.when.repeats(),
                    frequent: matches!(s.when, Recurrence::Every { .. }),
                })
            };
            if late <= ON_TIME_GRACE {
                events.push(due_event(false));
                continue;
            }
            let limit = if s.when.repeats() {
                CATCH_UP_LIMIT
            } else {
                ONCE_CATCH_UP_LIMIT
            };
            match s.missed {
                Missed::CatchUp if late <= limit => events.push(due_event(true)),
                // A short repeat that is skipped on purpose is not worth a notification.
                Missed::Skip if matches!(s.when, Recurrence::Every { .. }) => {}
                _ => events.push(ScheduleEvent::Skipped {
                    title: s.title.clone(),
                    scheduled,
                }),
            }
        }
        // A one-time schedule that has fired is finished.
        let before = state.schedules.len();
        state
            .schedules
            .retain(|s| s.when.repeats() || s.next_due.is_some());
        if !events.is_empty() || state.schedules.len() != before {
            // Saved before anything is delivered: a crash now never fires them twice.
            self.save(&state);
            for event in events {
                deliver(&mut state, event);
            }
            notify(&state, ScheduleEvent::Changed);
        }
        let soonest = state
            .schedules
            .iter()
            .filter(|s| s.enabled)
            .filter_map(|s| s.next_due)
            .min()?;
        let wait = (soonest - now).to_std().unwrap_or_default();
        Some((wait + Duration::from_millis(1)).min(MAX_SLEEP))
    }

    /// Start the firing task once (needs a tokio runtime; without one it starts on the next call
    /// that has one).
    fn ensure_running(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        {
            let mut state = self.state();
            if state.running {
                return;
            }
            state.running = true;
        }
        let weak: Weak<Inner> = Arc::downgrade(&self.0);
        let wake = Arc::clone(&self.0.wake);
        handle.spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else { break };
                let wait = ScheduleRegistry(inner).tick();
                let notified = wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match wait {
                    Some(wait) => {
                        tokio::select! {
                            () = tokio::time::sleep(wait) => {}
                            () = notified => {}
                        }
                    }
                    None => notified.await,
                }
            }
        });
    }
}

fn write_atomic(path: &Path, data: &FileData) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(data)?)?;
    std::fs::rename(&tmp, path)
}

fn notify(state: &State, event: ScheduleEvent) {
    if let Some(tx) = &state.listener {
        let _ = tx.send(event);
    }
}

/// Send to the listener; keep for later when nobody (any more) listens.
fn deliver(state: &mut State, event: ScheduleEvent) {
    let delivered = state
        .listener
        .as_ref()
        .is_some_and(|tx| tx.send(event.clone()).is_ok());
    if !delivered {
        state.listener = None;
        state.backlog.push(event);
        if state.backlog.len() > MAX_BACKLOG {
            state.backlog.remove(0);
        }
    }
}

/// One line about a schedule for the model ("calendar brief: every weekday at 8:00 AM (ask).
/// Next: Friday 8:00 AM.").
pub fn schedule_line(s: &Schedule, now: DateTime<Utc>, zone: &Zone) -> String {
    let when = s.when.describe(now, zone);
    let next = match (s.enabled, s.next_due) {
        (true, Some(at)) => format!(" Next: {}.", recur::when_text(at, now, zone, " ")),
        (false, _) => " Switched off.".to_owned(),
        _ => String::new(),
    };
    format!("{}: {when} ({}).{next}", s.title, s.run.kind())
}

#[cfg(test)]
mod tests;
