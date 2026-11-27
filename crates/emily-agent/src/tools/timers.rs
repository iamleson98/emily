//! Timers and alarms that Emily announces aloud.
//!
//! The [`TimerRegistry`] is owned by the app's runtime (like the job registry) and handed to the
//! three tools: `set_timer`, `list_timers`, `cancel_timer`. Active timers are kept in a JSON
//! file so they survive a restart; one background task sleeps until the next one is due and
//! reports it to a single listener (the orchestrator) as a [`TimerEvent`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use emily_llm::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc::UnboundedSender};

use super::{Tool, ToolContext, opt_str_field};
use crate::error::AgentError;

/// Most timers and alarms active at once.
pub const MAX_ACTIVE: usize = 50;
/// How far ahead a timer may be set.
pub const MAX_AHEAD: Duration = Duration::from_secs(7 * 24 * 3600);
/// Shortest timer.
pub const MIN_DURATION: Duration = Duration::from_secs(1);
/// A timer that came due while Emily was not running still rings if it is at most this late.
pub const MAX_MISSED_LATENESS: Duration = Duration::from_secs(10 * 60);
/// The loop re-reads the wall clock at least this often (the system clock can jump, and the
/// computer can sleep through a timer).
const MAX_SLEEP: Duration = Duration::from_secs(30);
/// Events kept for delivery while nobody listens.
const MAX_BACKLOG: usize = 16;
/// File name inside the data directory.
pub const FILE_NAME: &str = "timers.json";

/// A countdown or a time of day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimerKind {
    /// "in ten minutes".
    Timer,
    /// "at 7:00".
    Alarm,
}

/// One active timer or alarm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timer {
    /// Unique number.
    pub id: u64,
    /// What it is for ("pasta"); empty when the user gave none.
    pub label: String,
    /// Timer or alarm.
    pub kind: TimerKind,
    /// When it rings.
    pub fire_at: DateTime<Utc>,
    /// When it was set.
    pub created: DateTime<Utc>,
}

impl Timer {
    fn display_label(&self) -> &str {
        if self.label.is_empty() {
            match self.kind {
                TimerKind::Timer => "timer",
                TimerKind::Alarm => "alarm",
            }
        } else {
            &self.label
        }
    }
}

/// What the registry tells its listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerEvent {
    /// A timer rang.
    Fired {
        /// Its label (may be empty).
        label: String,
        /// Timer or alarm.
        kind: TimerKind,
        /// When it was due.
        scheduled: DateTime<Utc>,
    },
    /// A timer came due while Emily was not running, too long ago to ring now.
    Missed {
        /// Its label (may be empty).
        label: String,
        /// Timer or alarm.
        kind: TimerKind,
        /// When it was due.
        scheduled: DateTime<Utc>,
    },
    /// The set of active timers changed: re-read [`TimerRegistry::list`].
    Changed,
}

impl TimerEvent {
    /// The sentence to say aloud (and to post as a notification); `None` for `Changed`.
    pub fn spoken(&self) -> Option<String> {
        match self {
            Self::Fired {
                label,
                kind,
                scheduled,
            } => Some(fired_text(label, *kind, *scheduled)),
            Self::Missed {
                label,
                kind,
                scheduled,
            } => Some(missed_text(label, *kind, *scheduled)),
            Self::Changed => None,
        }
    }
}

fn clock_text(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%-I:%M %p").to_string()
}

/// "Your pasta timer is done." / "It's 7:00 AM, your alarm."
pub fn fired_text(label: &str, kind: TimerKind, scheduled: DateTime<Utc>) -> String {
    match (kind, label.is_empty()) {
        (TimerKind::Timer, true) => "Your timer is done.".into(),
        (TimerKind::Timer, false) => format!("Your {label} timer is done."),
        (TimerKind::Alarm, true) => format!("It's {}, your alarm.", clock_text(scheduled)),
        (TimerKind::Alarm, false) => {
            format!("It's {}, your {label} alarm.", clock_text(scheduled))
        }
    }
}

/// "Your 7:00 AM alarm went off while I was not running."
pub fn missed_text(label: &str, kind: TimerKind, scheduled: DateTime<Utc>) -> String {
    let what = match (kind, label.is_empty()) {
        (TimerKind::Timer, true) => "timer".to_owned(),
        (TimerKind::Timer, false) => format!("{label} timer"),
        (TimerKind::Alarm, true) => format!("{} alarm", clock_text(scheduled)),
        (TimerKind::Alarm, false) => format!("{label} alarm, set for {},", clock_text(scheduled)),
    };
    format!("Your {what} went off while I was not running.")
}

/// Where "now" comes from. Production reads the wall clock; tests derive it from tokio's
/// (pausable) clock so firing can be tested without waiting.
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
    timers: Vec<Timer>,
    next_id: u64,
    listener: Option<UnboundedSender<TimerEvent>>,
    backlog: Vec<TimerEvent>,
    running: bool,
}

struct Inner {
    state: Mutex<State>,
    wake: Arc<Notify>,
    path: Option<PathBuf>,
    clock: Clock,
}

impl Inner {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct FileData {
    #[serde(default)]
    timers: Vec<Timer>,
}

/// The shared set of active timers. Cheap to clone; all clones are the same registry.
#[derive(Clone)]
pub struct TimerRegistry(Arc<Inner>);

impl Default for TimerRegistry {
    fn default() -> Self {
        Self::in_memory()
    }
}

/// How a cancellation went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// These were cancelled.
    Cancelled(Vec<Timer>),
    /// Several match the label: nothing was cancelled.
    Ambiguous(Vec<Timer>),
    /// Nothing matches (or nothing is set).
    NoMatch,
}

impl TimerRegistry {
    /// A registry that is not saved anywhere (one-shot commands, tests).
    pub fn in_memory() -> Self {
        Self::build(None, Clock::Wall)
    }

    /// A registry saved in `path` (loaded now, rewritten on every change). Timers that came due
    /// while Emily was not running ring at once when at most ten minutes late; older ones are
    /// dropped and reported once as [`TimerEvent::Missed`]. Starts the firing task, so call it
    /// inside a tokio runtime.
    pub fn open(path: PathBuf) -> Self {
        let reg = Self::build(Some(path), Clock::Wall);
        reg.load();
        reg.ensure_running();
        reg
    }

    /// The default location: `<data_dir>/timers.json`.
    pub fn default_path() -> Option<PathBuf> {
        emily_core::paths::data_dir()
            .ok()
            .map(|d| d.join(FILE_NAME))
    }

    fn build(path: Option<PathBuf>, clock: Clock) -> Self {
        Self(Arc::new(Inner {
            state: Mutex::new(State::default()),
            wake: Arc::new(Notify::new()),
            path,
            clock,
        }))
    }

    /// Test constructor: time follows tokio's clock (use `start_paused`), starting at `start`.
    #[cfg(test)]
    pub(crate) fn for_test(path: Option<PathBuf>, start: DateTime<Utc>) -> Self {
        Self::build(
            path,
            Clock::Tokio {
                wall: start,
                at: tokio::time::Instant::now(),
            },
        )
    }

    /// Will a timer set in this registry actually ring? Only when it is saved on disk (the
    /// voice assistant's registry, which the voice app's listener announces) or someone
    /// listens. A plain in-memory registry (`emily chat` / `ask`, tests) would accept a timer
    /// and then never announce it, so the timer tools are not offered with it.
    pub fn rings(&self) -> bool {
        self.0.path.is_some() || self.0.state().listener.is_some()
    }

    /// The current time as this registry sees it.
    pub fn now(&self) -> DateTime<Utc> {
        self.0.clock.now()
    }

    /// Receive [`TimerEvent`]s from now on (replacing any earlier listener). Rings and misses
    /// that happened while nobody listened are delivered first.
    pub fn set_listener(&self, tx: UnboundedSender<TimerEvent>) {
        let mut state = self.0.state();
        for event in std::mem::take(&mut state.backlog) {
            let _ = tx.send(event);
        }
        state.listener = Some(tx);
    }

    /// Active timers, soonest first.
    pub fn list(&self) -> Vec<Timer> {
        let mut timers = self.0.state().timers.clone();
        timers.sort_by_key(|t| (t.fire_at, t.id));
        timers
    }

    /// The soonest active timer.
    pub fn next(&self) -> Option<Timer> {
        self.list().into_iter().next()
    }

    /// Set a timer or alarm ringing at `fire_at`. Fails with a message for the model when the
    /// time is out of range or too many are active.
    pub fn add(
        &self,
        label: &str,
        kind: TimerKind,
        fire_at: DateTime<Utc>,
    ) -> Result<Timer, String> {
        let now = self.now();
        let ahead = (fire_at - now).to_std().unwrap_or_default();
        if ahead < MIN_DURATION {
            return Err("That time is already past or less than a second away.".into());
        }
        if ahead > MAX_AHEAD {
            return Err(
                "Too far ahead: timers and alarms go up to 7 days. For later, use the Reminders \
                 app if a reminders tool exists."
                    .into(),
            );
        }
        let timer = {
            let mut state = self.0.state();
            if state.timers.len() >= MAX_ACTIVE {
                return Err(format!(
                    "{MAX_ACTIVE} timers are already active; cancel some first."
                ));
            }
            state.next_id += 1;
            let timer = Timer {
                id: state.next_id,
                label: label.trim().to_owned(),
                kind,
                fire_at,
                created: now,
            };
            state.timers.push(timer.clone());
            self.save(&state);
            notify(&state, TimerEvent::Changed);
            timer
        };
        self.ensure_running();
        self.0.wake.notify_one();
        Ok(timer)
    }

    /// Cancel by label (case-insensitive; an exact match wins over a partial one), or all.
    /// With no label and `all` false, the only active timer is cancelled when there is just one.
    pub fn cancel(&self, label: Option<&str>, all: bool) -> CancelOutcome {
        let mut state = self.0.state();
        if state.timers.is_empty() {
            return CancelOutcome::NoMatch;
        }
        let mut matches: Vec<Timer> = if all {
            state.timers.clone()
        } else if let Some(label) = label.map(str::to_lowercase).filter(|l| !l.is_empty()) {
            let exact: Vec<Timer> = state
                .timers
                .iter()
                .filter(|t| t.label.to_lowercase() == label)
                .cloned()
                .collect();
            if exact.is_empty() {
                state
                    .timers
                    .iter()
                    .filter(|t| {
                        let own = t.display_label().to_lowercase();
                        own.contains(&label) || label.contains(&own)
                    })
                    .cloned()
                    .collect()
            } else {
                exact
            }
        } else {
            state.timers.clone()
        };
        matches.sort_by_key(|t| (t.fire_at, t.id));
        if matches.is_empty() {
            return CancelOutcome::NoMatch;
        }
        if matches.len() > 1 && !all {
            return CancelOutcome::Ambiguous(matches);
        }
        state
            .timers
            .retain(|t| !matches.iter().any(|m| m.id == t.id));
        self.save(&state);
        notify(&state, TimerEvent::Changed);
        drop(state);
        self.0.wake.notify_one();
        CancelOutcome::Cancelled(matches)
    }

    fn load(&self) {
        let Some(path) = &self.0.path else { return };
        let data: FileData = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                tracing::warn!("ignoring unreadable {}: {e}", path.display());
                FileData::default()
            }),
            Err(_) => FileData::default(),
        };
        let now = self.now();
        let mut state = self.0.state();
        state.next_id = data.timers.iter().map(|t| t.id).max().unwrap_or(0);
        let mut dropped = false;
        for timer in data.timers {
            let late = (now - timer.fire_at).to_std().unwrap_or_default();
            if timer.fire_at <= now && late > MAX_MISSED_LATENESS {
                dropped = true;
                push_backlog(
                    &mut state,
                    TimerEvent::Missed {
                        label: timer.label,
                        kind: timer.kind,
                        scheduled: timer.fire_at,
                    },
                );
            } else {
                // Due but only just: the firing loop rings it at once.
                state.timers.push(timer);
            }
        }
        if dropped {
            self.save(&state);
        }
    }

    /// Write the file atomically (temp file, then rename). Failures are logged: a timer that
    /// cannot be saved still rings this run.
    fn save(&self, state: &State) {
        let Some(path) = &self.0.path else { return };
        let data = FileData {
            timers: state.timers.clone(),
        };
        if let Err(e) = write_atomic(path, &data) {
            tracing::warn!("could not save timers to {}: {e}", path.display());
        }
    }

    /// Ring everything due; returns how long until the next one (capped), or `None` when no
    /// timer is active.
    fn tick(&self) -> Option<Duration> {
        let now = self.now();
        let mut state = self.0.state();
        let (due, rest): (Vec<Timer>, Vec<Timer>) = std::mem::take(&mut state.timers)
            .into_iter()
            .partition(|t| t.fire_at <= now);
        state.timers = rest;
        if !due.is_empty() {
            let mut due = due;
            due.sort_by_key(|t| (t.fire_at, t.id));
            self.save(&state);
            for t in due {
                let event = TimerEvent::Fired {
                    label: t.label,
                    kind: t.kind,
                    scheduled: t.fire_at,
                };
                deliver(&mut state, event);
            }
            notify(&state, TimerEvent::Changed);
        }
        let soonest = state.timers.iter().map(|t| t.fire_at).min()?;
        let wait = (soonest - now).to_std().unwrap_or_default();
        // Round up to the next millisecond so the timer is due when the sleep ends.
        Some((wait + Duration::from_millis(1)).min(MAX_SLEEP))
    }

    /// Start the firing task once (needs a tokio runtime; without one it starts on the next
    /// call that has one).
    fn ensure_running(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        {
            let mut state = self.0.state();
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
                let wait = TimerRegistry(inner).tick();
                // Registered before sleeping so a timer added right now is not missed.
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

fn notify(state: &State, event: TimerEvent) {
    if let Some(tx) = &state.listener {
        let _ = tx.send(event);
    }
}

fn push_backlog(state: &mut State, event: TimerEvent) {
    state.backlog.push(event);
    if state.backlog.len() > MAX_BACKLOG {
        state.backlog.remove(0);
    }
}

/// Send to the listener; keep for later when nobody (any more) listens.
fn deliver(state: &mut State, event: TimerEvent) {
    let delivered = state
        .listener
        .as_ref()
        .is_some_and(|tx| tx.send(event.clone()).is_ok());
    if !delivered {
        state.listener = None;
        push_backlog(state, event);
    }
}

// ---- time parsing and wording ---------------------------------------------------------------

/// Resolve an "at" argument to a UTC instant, relative to `now`: "HH:MM" (24-hour, local; the
/// next such time, tomorrow when it has passed today) or a local ISO date-time
/// ("2026-03-01T07:30", "2026-03-01 07:30:00"; an RFC 3339 time with an offset also works).
pub fn parse_at(text: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    let text = text.trim();
    let bad = || {
        format!(
            "Could not understand the time \"{text}\". Use 24-hour HH:MM (e.g. 07:30) or a local \
             date-time like 2026-03-01T07:30."
        )
    };
    let local_now = now.with_timezone(&Local);
    if let Ok(time) = NaiveTime::parse_from_str(text, "%H:%M")
        .or_else(|_| NaiveTime::parse_from_str(text, "%H:%M:%S"))
    {
        let today = local_now.date_naive();
        for date in [
            today,
            today + chrono::Days::new(1),
            today + chrono::Days::new(2),
        ] {
            if let Some(at) = local_to_utc(date, time)
                && at > now
            {
                return Ok(at);
            }
        }
        return Err(bad());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, fmt) {
            return local_to_utc(naive.date(), naive.time()).ok_or_else(bad);
        }
    }
    Err(bad())
}

fn local_to_utc(date: NaiveDate, time: NaiveTime) -> Option<DateTime<Utc>> {
    Local
        .from_local_datetime(&date.and_time(time))
        .earliest()
        .map(|t| t.with_timezone(&Utc))
}

fn plural(n: u64, unit: &str) -> String {
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// "10 minutes", "7 minutes 12 seconds", "1 hour 5 minutes", "2 days 3 hours".
pub fn human_duration(d: Duration) -> String {
    let secs = d.as_secs().max(1);
    let (days, hours, minutes, seconds) = (
        secs / 86_400,
        secs % 86_400 / 3600,
        secs % 3600 / 60,
        secs % 60,
    );
    let parts: Vec<String> = if days > 0 {
        vec![plural(days, "day"), plural(hours, "hour")]
    } else if hours > 0 {
        vec![plural(hours, "hour"), plural(minutes, "minute")]
    } else if minutes > 0 {
        vec![plural(minutes, "minute"), plural(seconds, "second")]
    } else {
        vec![plural(seconds, "second")]
    };
    parts
        .into_iter()
        .filter(|p| !p.starts_with("0 "))
        .collect::<Vec<_>>()
        .join(" ")
}

/// "14:32", with "tomorrow" or the date when it is not today.
fn ring_time(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let (at, now) = (at.with_timezone(&Local), now.with_timezone(&Local));
    let clock = at.format("%H:%M");
    let days = (at.date_naive() - now.date_naive()).num_days();
    match days {
        0 => clock.to_string(),
        1 => format!("{clock} tomorrow"),
        _ => format!("{clock} on {}", at.format("%A %-d %B")),
    }
}

// ---- tools ----------------------------------------------------------------------------------

/// `set_timer`.
pub struct SetTimer {
    timers: TimerRegistry,
}

/// `list_timers`.
pub struct ListTimers {
    timers: TimerRegistry,
}

/// `cancel_timer`.
pub struct CancelTimer {
    timers: TimerRegistry,
}

impl SetTimer {
    /// A tool adding to `timers`.
    pub fn new(timers: TimerRegistry) -> Self {
        Self { timers }
    }
}

impl ListTimers {
    /// A tool reading `timers`.
    pub fn new(timers: TimerRegistry) -> Self {
        Self { timers }
    }
}

impl CancelTimer {
    /// A tool cancelling in `timers`.
    pub fn new(timers: TimerRegistry) -> Self {
        Self { timers }
    }
}

/// The three tools for `timers`.
pub fn timer_tools(timers: &TimerRegistry) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SetTimer::new(timers.clone())),
        Arc::new(ListTimers::new(timers.clone())),
        Arc::new(CancelTimer::new(timers.clone())),
    ]
}

#[async_trait]
impl Tool for SetTimer {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "set_timer".into(),
            description: "Set a countdown timer (duration_secs) or an alarm at a clock time (at). \
                Emily announces it aloud when it rings. For today only, up to 7 days; for \
                reminders days ahead use the Reminders app if a reminders tool exists."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "duration_secs": {
                        "type": "number",
                        "description": "Seconds from now, e.g. 600 for ten minutes."
                    },
                    "at": {
                        "type": "string",
                        "description": "Alarm time: 24-hour local HH:MM (next occurrence) or a \
                            local date-time like 2026-03-01T07:30."
                    },
                    "label": {"type": "string", "description": "What it is for, e.g. pasta."}
                }
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Setting that.".into())
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let label = opt_str_field(&input, "label").unwrap_or_default();
        let duration = input.get("duration_secs").filter(|v| !v.is_null());
        let at = opt_str_field(&input, "at");
        let now = self.timers.now();
        let (kind, fire_at, how) = match (duration, at) {
            (Some(_), Some(_)) | (None, None) => {
                return Err(AgentError::tool(
                    "give exactly one of `duration_secs` (a timer) or `at` (an alarm)",
                ));
            }
            (Some(d), None) => {
                let secs = d
                    .as_f64()
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .ok_or_else(|| AgentError::tool("`duration_secs` must be a positive number"))?;
                if secs > MAX_AHEAD.as_secs_f64() {
                    return Err(AgentError::tool(
                        "too far ahead: timers go up to 7 days (use the Reminders app for later)",
                    ));
                }
                let d = Duration::from_millis((secs * 1000.0).round() as u64);
                let fire_at = now + chrono::Duration::from_std(d).unwrap_or_default();
                (TimerKind::Timer, fire_at, Some(human_duration(d)))
            }
            (None, Some(at)) => (
                TimerKind::Alarm,
                parse_at(at, now).map_err(AgentError::tool)?,
                None,
            ),
        };
        let timer = self
            .timers
            .add(label, kind, fire_at)
            .map_err(AgentError::tool)?;
        let when = ring_time(timer.fire_at, now);
        let name = if label.is_empty() { None } else { Some(label) };
        Ok(match (kind, name) {
            (TimerKind::Timer, Some(l)) => format!(
                "Timer set: {l}, {}, rings at {when}.",
                how.unwrap_or_default()
            ),
            (TimerKind::Timer, None) => {
                format!("Timer set: {}, rings at {when}.", how.unwrap_or_default())
            }
            (TimerKind::Alarm, Some(l)) => format!("Alarm set: {l}, rings at {when}."),
            (TimerKind::Alarm, None) => format!("Alarm set for {when}."),
        })
    }
}

#[async_trait]
impl Tool for ListTimers {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_timers".into(),
            description: "List the active timers and alarms with the time left on each.".into(),
            input_schema: json!({"type": "object", "properties": {}}),
        }
    }

    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let now = self.timers.now();
        let timers = self.timers.list();
        if timers.is_empty() {
            return Ok("No timers or alarms are set.".into());
        }
        let lines: Vec<String> = timers
            .iter()
            .map(|t| {
                let left = (t.fire_at - now).to_std().unwrap_or_default();
                let extra = match t.kind {
                    TimerKind::Alarm => format!(" (alarm at {})", ring_time(t.fire_at, now)),
                    TimerKind::Timer => String::new(),
                };
                format!(
                    "{}{extra}: {} left",
                    t.display_label(),
                    human_duration(left)
                )
            })
            .collect();
        Ok(lines.join("\n"))
    }
}

#[async_trait]
impl Tool for CancelTimer {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cancel_timer".into(),
            description: "Cancel a timer or alarm by its label, or every one with all=true. \
                With neither, cancels the only active one."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "label": {"type": "string", "description": "Which one, e.g. pasta."},
                    "all": {"type": "boolean", "description": "Cancel all of them."}
                }
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let label = opt_str_field(&input, "label");
        let all = input.get("all").and_then(Value::as_bool).unwrap_or(false);
        let now = self.timers.now();
        let describe = |timers: &[Timer]| {
            timers
                .iter()
                .map(|t| {
                    let left = (t.fire_at - now).to_std().unwrap_or_default();
                    format!("{} ({} left)", t.display_label(), human_duration(left))
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        Ok(match self.timers.cancel(label, all) {
            CancelOutcome::Cancelled(done) if done.len() == 1 => {
                format!("Cancelled: {}.", done[0].display_label())
            }
            CancelOutcome::Cancelled(done) => {
                format!("Cancelled {}: {}.", done.len(), describe(&done))
            }
            CancelOutcome::Ambiguous(found) => format!(
                "Nothing cancelled: several match: {}. Ask which one, or cancel all.",
                describe(&found)
            ),
            CancelOutcome::NoMatch => match label {
                Some(l) => format!("No timer or alarm matches \"{l}\"."),
                None => "No timers or alarms are set.".into(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};
    use tokio::sync::mpsc::unbounded_channel;

    fn start() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2030, 6, 1, 12, 0, 0).unwrap()
    }

    fn secs(n: i64) -> chrono::Duration {
        chrono::Duration::seconds(n)
    }

    fn reg() -> TimerRegistry {
        TimerRegistry::for_test(None, start())
    }

    async fn call(tool: &dyn Tool, input: Value) -> Result<String, AgentError> {
        let dir = TempDir::new("timer-ctx");
        tool.call(input, &test_ctx(dir.path())).await
    }

    #[tokio::test(start_paused = true)]
    async fn set_list_and_cancel_by_label() {
        let r = reg();
        let set = SetTimer::new(r.clone());
        let out = call(&set, json!({"duration_secs": 600, "label": "pasta"}))
            .await
            .unwrap();
        assert!(
            out.starts_with("Timer set: pasta, 10 minutes, rings at "),
            "{out}"
        );
        call(&set, json!({"duration_secs": 90, "label": "tea"}))
            .await
            .unwrap();
        let list = call(&ListTimers::new(r.clone()), json!({})).await.unwrap();
        assert_eq!(
            list,
            "tea: 1 minute 30 seconds left\npasta: 10 minutes left"
        );

        tokio::time::advance(Duration::from_secs(48)).await;
        let list = call(&ListTimers::new(r.clone()), json!({})).await.unwrap();
        assert!(list.contains("tea: 42 seconds left"), "{list}");

        let cancel = CancelTimer::new(r.clone());
        assert_eq!(
            call(&cancel, json!({"label": "PAS"})).await.unwrap(),
            "Cancelled: pasta."
        );
        assert_eq!(r.list().len(), 1);
        assert!(
            call(&cancel, json!({"label": "bread"}))
                .await
                .unwrap()
                .starts_with("No timer")
        );
        // No label, one left: that one.
        assert_eq!(call(&cancel, json!({})).await.unwrap(), "Cancelled: tea.");
        assert_eq!(
            call(&ListTimers::new(r), json!({})).await.unwrap(),
            "No timers or alarms are set."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ambiguous_cancel_lists_matches_and_all_cancels_everything() {
        let r = reg();
        r.add("egg one", TimerKind::Timer, start() + secs(60))
            .unwrap();
        r.add("egg two", TimerKind::Timer, start() + secs(120))
            .unwrap();
        let cancel = CancelTimer::new(r.clone());
        let out = call(&cancel, json!({"label": "egg"})).await.unwrap();
        assert!(
            out.starts_with("Nothing cancelled: several match: egg one"),
            "{out}"
        );
        assert_eq!(r.list().len(), 2);
        // An exact label wins over partial matches.
        r.add("egg", TimerKind::Timer, start() + secs(30)).unwrap();
        assert_eq!(
            call(&cancel, json!({"label": "egg"})).await.unwrap(),
            "Cancelled: egg."
        );
        assert!(
            call(&cancel, json!({"all": true}))
                .await
                .unwrap()
                .starts_with("Cancelled 2")
        );
        assert!(r.list().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn limits_are_enforced() {
        let r = reg();
        let set = SetTimer::new(r.clone());
        assert!(call(&set, json!({"duration_secs": 0.2})).await.is_err());
        assert!(call(&set, json!({"duration_secs": 0})).await.is_err());
        assert!(
            call(&set, json!({"duration_secs": 8 * 24 * 3600}))
                .await
                .is_err()
        );
        assert!(call(&set, json!({})).await.is_err());
        assert!(
            call(&set, json!({"duration_secs": 5, "at": "23:00"}))
                .await
                .is_err()
        );
        assert!(call(&set, json!({"at": "nonsense"})).await.is_err());
        assert!(call(&set, json!({"duration_secs": 1})).await.is_ok());
        assert!(
            call(&set, json!({"duration_secs": 7 * 24 * 3600}))
                .await
                .is_ok()
        );
        for i in 2..MAX_ACTIVE {
            r.add(
                &format!("t{i}"),
                TimerKind::Timer,
                start() + secs(100 + i as i64),
            )
            .unwrap();
        }
        assert_eq!(r.list().len(), MAX_ACTIVE);
        let err = r
            .add("one more", TimerKind::Timer, start() + secs(500))
            .unwrap_err();
        assert!(err.contains("50"), "{err}");
    }

    #[test]
    fn parses_clock_times_and_dates() {
        let now = Utc::now();
        let local = now.with_timezone(&Local);
        // A time a few hours ahead is today or tomorrow, always in the future and < 24h away.
        for text in ["00:00", "12:30", "23:59", "7:05", "07:05:30"] {
            let at = parse_at(text, now).unwrap();
            assert!(
                at > now && at - now <= chrono::Duration::hours(25),
                "{text}"
            );
        }
        // The current minute has passed: the next occurrence is tomorrow.
        let same = local.format("%H:%M").to_string();
        let at = parse_at(&same, now).unwrap();
        assert!(at - now > chrono::Duration::hours(23), "{same}");
        // ISO local date-times, with and without seconds and a space.
        let a = parse_at("2031-03-01T07:30", now)
            .unwrap()
            .with_timezone(&Local);
        assert_eq!(a.format("%Y-%m-%d %H:%M").to_string(), "2031-03-01 07:30");
        assert_eq!(
            parse_at("2031-03-01 07:30:00", now).unwrap(),
            a.with_timezone(&Utc)
        );
        assert!(parse_at("2031-03-01T07:30:00Z", now).is_ok());
        for bad in ["", "25:00", "7pm", "tomorrow", "12:61"] {
            assert!(parse_at(bad, now).is_err(), "{bad}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn alarms_via_at_are_alarms() {
        let r = TimerRegistry::for_test(None, Utc::now());
        let out = call(
            &SetTimer::new(r.clone()),
            json!({"at": "23:59", "label": "bed"}),
        )
        .await
        .unwrap();
        assert!(out.starts_with("Alarm set: bed, rings at "), "{out}");
        assert_eq!(r.list()[0].kind, TimerKind::Alarm);
        assert!(
            call(&ListTimers::new(r), json!({}))
                .await
                .unwrap()
                .contains("(alarm at ")
        );
    }

    #[test]
    fn durations_read_naturally() {
        let d = |s| human_duration(Duration::from_secs(s));
        assert_eq!(d(1), "1 second");
        assert_eq!(d(45), "45 seconds");
        assert_eq!(d(600), "10 minutes");
        assert_eq!(d(432), "7 minutes 12 seconds");
        assert_eq!(d(3900), "1 hour 5 minutes");
        assert_eq!(d(3600), "1 hour");
        assert_eq!(d(2 * 86_400 + 3 * 3600), "2 days 3 hours");
    }

    #[tokio::test(start_paused = true)]
    async fn timers_fire_in_order_and_the_list_updates() {
        let r = reg();
        let (tx, mut rx) = unbounded_channel();
        r.set_listener(tx);
        r.add("b", TimerKind::Timer, start() + secs(20)).unwrap();
        r.add("a", TimerKind::Timer, start() + secs(10)).unwrap();
        let mut fired = Vec::new();
        while fired.len() < 2 {
            match rx.recv().await.unwrap() {
                TimerEvent::Fired { label, .. } => fired.push((label, r.now())),
                TimerEvent::Changed | TimerEvent::Missed { .. } => {}
            }
        }
        assert_eq!(fired[0].0, "a");
        assert_eq!(fired[1].0, "b");
        assert!(fired[0].1 >= start() + secs(10) && fired[0].1 < start() + secs(11));
        assert!(fired[1].1 >= start() + secs(20) && fired[1].1 < start() + secs(21));
        assert!(r.list().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_cancelled_before_it_rings_never_fires_and_rings_wait_for_a_listener() {
        let r = reg();
        r.add("gone", TimerKind::Timer, start() + secs(5)).unwrap();
        r.add("kept", TimerKind::Alarm, start() + secs(8)).unwrap();
        r.cancel(Some("gone"), false);
        tokio::time::sleep(Duration::from_secs(60)).await;
        // Nobody listened: the ring is kept and delivered when someone does.
        let (tx, mut rx) = unbounded_channel();
        r.set_listener(tx);
        match rx.recv().await.unwrap() {
            TimerEvent::Fired { label, kind, .. } => {
                assert_eq!((label.as_str(), kind), ("kept", TimerKind::Alarm));
            }
            other => panic!("{other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn persistence_round_trips_and_is_atomic() {
        let dir = TempDir::new("timers-persist");
        let path = dir.path().join("sub").join(FILE_NAME);
        let r = TimerRegistry::for_test(Some(path.clone()), start());
        r.add("pasta", TimerKind::Timer, start() + secs(600))
            .unwrap();
        r.add("", TimerKind::Alarm, start() + secs(3000)).unwrap();
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());
        r.cancel(Some("pasta"), false);
        r.add("tea", TimerKind::Timer, start() + secs(100)).unwrap();

        let again = TimerRegistry::for_test(Some(path.clone()), start() + secs(10));
        again.load();
        let list = again.list();
        assert_eq!(
            list.iter()
                .map(|t| (t.label.as_str(), t.kind))
                .collect::<Vec<_>>(),
            [("tea", TimerKind::Timer), ("", TimerKind::Alarm)]
        );
        // Ids carry on rather than repeat.
        let t = again
            .add("new", TimerKind::Timer, start() + secs(900))
            .unwrap();
        assert_eq!(t.id, 4);
        // A corrupt file is ignored, not fatal.
        std::fs::write(&path, b"{not json").unwrap();
        let broken = TimerRegistry::for_test(Some(path), start());
        broken.load();
        assert!(broken.list().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn missed_timers_ring_when_recent_and_are_reported_when_old() {
        let dir = TempDir::new("timers-missed");
        let path = dir.path().join(FILE_NAME);
        let r = TimerRegistry::for_test(Some(path.clone()), start());
        r.add("recent", TimerKind::Timer, start() + secs(100))
            .unwrap();
        r.add("old", TimerKind::Alarm, start() + secs(50)).unwrap();
        r.add("future", TimerKind::Timer, start() + secs(5000))
            .unwrap();
        drop(r);

        // Emily comes back 700 s later: "old" is 650 s late (> 10 min), "recent" 600 s (= 10 min).
        let back = TimerRegistry::for_test(Some(path.clone()), start() + secs(700));
        back.load();
        let (tx, mut rx) = unbounded_channel();
        back.set_listener(tx);
        match rx.try_recv().unwrap() {
            TimerEvent::Missed {
                label,
                kind,
                scheduled,
            } => {
                assert_eq!((label.as_str(), kind), ("old", TimerKind::Alarm));
                assert_eq!(scheduled, start() + secs(50));
            }
            other => panic!("{other:?}"),
        }
        assert!(rx.try_recv().is_err());
        // The dropped one is gone from the file too; the recent one rings at once.
        let saved: FileData = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.timers.len(), 2);
        back.ensure_running();
        loop {
            match rx.recv().await.unwrap() {
                TimerEvent::Fired { label, .. } => {
                    assert_eq!(label, "recent");
                    break;
                }
                TimerEvent::Changed => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(back.list().len(), 1);
    }

    #[test]
    fn spoken_texts() {
        let at = Utc.with_ymd_and_hms(2030, 6, 1, 7, 0, 0).unwrap();
        assert_eq!(
            fired_text("pasta", TimerKind::Timer, at),
            "Your pasta timer is done."
        );
        assert_eq!(fired_text("", TimerKind::Timer, at), "Your timer is done.");
        let clock = clock_text(at);
        assert_eq!(
            fired_text("", TimerKind::Alarm, at),
            format!("It's {clock}, your alarm.")
        );
        assert_eq!(
            missed_text("", TimerKind::Alarm, at),
            format!("Your {clock} alarm went off while I was not running.")
        );
        assert_eq!(
            missed_text("pasta", TimerKind::Timer, at),
            "Your pasta timer went off while I was not running."
        );
        assert_eq!(TimerEvent::Changed.spoken(), None);
    }

    #[test]
    fn tools_are_harmless_with_valid_specs() {
        let tools = timer_tools(&reg());
        let names: Vec<_> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["set_timer", "list_timers", "cancel_timer"]);
        for t in &tools {
            assert!(!t.sensitive() && !t.untrusted());
            assert_eq!(t.spec().input_schema["type"], "object");
        }
    }
}
