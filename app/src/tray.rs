//! The menu-bar icon and its menu.
//!
//! What the menu shows is decided by [`TrayModel`], a plain struct fed with [`UiEvent`]s, so the
//! status line, the icon and the checkmarks are unit-tested without a menu bar. [`TrayView`]
//! draws it. The event loop that feeds both lives in [`crate::shell`].

use std::str::FromStr;
use std::time::Instant;

use anyhow::{Context, Result};
use emily_core::config::AssistantMode;
use emily_core::{AssistantState, Config};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::icon::{Frame, ICON_SIZE, IconKind, LevelFollower, kind_for, render_frame};
use crate::ui::{UiEvent, WakeStatus, truncate_chars};

/// Longest "Last: ..." line shown in the menu.
const LAST_LINE_CHARS: usize = 60;

/// The default hotkey, Option+Space.
fn default_hotkey() -> HotKey {
    HotKey::new(Some(Modifiers::ALT), Code::Space)
}

/// Parse the configured accelerator. An invalid one falls back to Option+Space and yields a
/// warning for the status line.
pub fn parse_hotkey(spec: &str) -> (HotKey, Option<String>) {
    match HotKey::from_str(spec) {
        Ok(key) => (key, None),
        Err(e) => (
            default_hotkey(),
            Some(format!(
                "Hotkey \"{spec}\" is not valid ({e}); using Alt+Space."
            )),
        ),
    }
}

/// Render an accelerator string with macOS modifier symbols: `Alt+Space` becomes `⌥Space`.
pub fn pretty_hotkey(spec: &str) -> String {
    spec.split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "alt" | "option" | "opt" => "⌥".to_owned(),
            "cmd" | "command" | "super" | "meta" => "⌘".to_owned(),
            "ctrl" | "control" => "⌃".to_owned(),
            "shift" => "⇧".to_owned(),
            _ => part.to_owned(),
        })
        .collect()
}

/// "hey emily" becomes "Hey Emily".
pub fn title_case(phrase: &str) -> String {
    phrase
        .split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Does `event` change anything the menu bar shows? The microphone level (15 times a second),
/// the sentence being spoken and the streamed reply do not; rebuilding the menu for them would
/// cost CPU for nothing.
pub fn affects_tray(event: &UiEvent) -> bool {
    !matches!(
        event,
        UiEvent::Level(_)
            | UiEvent::Reply(_)
            | UiEvent::Card(_)
            | UiEvent::Progress(_)
            | UiEvent::AssistantDelta(_)
            | UiEvent::WakeAck
    )
}

/// Setup problems stay visible; other notices clear on the next activity.
fn is_persistent_notice(notice: &str) -> bool {
    notice.starts_with("Setup needed")
}

/// The wake-word menu entries, in menu order.
const MODES: [AssistantMode; 3] = [
    AssistantMode::Wake,
    AssistantMode::Click,
    AssistantMode::Off,
];

/// What the menu bar shows, derived from the events the orchestrator sends.
#[derive(Debug, Clone, PartialEq)]
pub struct TrayModel {
    /// The conversation state.
    pub state: AssistantState,
    /// The microphone is open for a follow-up.
    pub follow_up: bool,
    /// A one-line message (setup needed, reload result, ...).
    pub notice: Option<String>,
    /// The orchestrator has loaded everything.
    pub ready: bool,
    /// The mode in effect.
    pub mode: AssistantMode,
    /// The wake-word detector's status.
    pub wake: WakeStatus,
    /// What the user said last.
    pub last: Option<String>,
    /// The hotkey, for display.
    pub hotkey_label: String,
    /// The wake phrase, for display.
    pub wake_phrase: String,
    /// The assistant's name (`agent.name`), for display.
    pub name: String,
    /// What the user is asked to do while Emily learns their voice.
    pub prompt: Option<String>,
    /// The background task's status line ("Working on: chess program, 2 min").
    pub task: Option<String>,
    /// Wake listening is paused from the menu ("Mute microphone").
    pub muted: bool,
    /// What Emily answered last, for "Copy last answer".
    pub last_answer: Option<String>,
    /// The "Today: ..." token line.
    pub usage: String,
}

/// Everything the menu shows, computed from the model. [`TrayView::refresh`] compares it with
/// what was drawn last and only touches the widgets that differ.
#[derive(Debug, Clone, PartialEq)]
pub struct Rendered {
    /// The status line.
    pub status: String,
    /// The "Last: ..." line.
    pub last: String,
    /// The label of the Talk item.
    pub talk: String,
    /// Hover text.
    pub tooltip: String,
    /// Which mode carries the checkmark.
    pub checks: [bool; 3],
    /// The "Mute microphone" checkmark.
    pub muted: bool,
    /// Muting means something (Emily is off: nothing opens the microphone anyway).
    pub can_mute: bool,
    /// There is an answer to copy.
    pub can_copy: bool,
    /// The "Today: ..." token line.
    pub usage: String,
    /// Which icon to show.
    pub icon: IconKind,
}

impl TrayModel {
    /// A model for the config at start-up, before anything has loaded.
    pub fn new(cfg: &Config, notice: Option<String>) -> Self {
        Self {
            state: AssistantState::Idle,
            follow_up: false,
            notice,
            ready: false,
            mode: cfg.assistant.mode,
            wake: WakeStatus::NotUsed,
            last: None,
            hotkey_label: pretty_hotkey(&cfg.hotkey.key),
            wake_phrase: title_case(&cfg.assistant.wake_phrase),
            name: cfg.agent.display_name().to_owned(),
            prompt: None,
            task: None,
            muted: false,
            last_answer: None,
            usage: String::new(),
        }
    }

    /// Everything the menu shows right now.
    pub fn render(&self) -> Rendered {
        Rendered {
            status: self.status_text(),
            last: self.last_text(),
            talk: if self.is_active() {
                "Stop".to_owned()
            } else {
                format!("Talk now ({})", self.hotkey_label)
            },
            tooltip: self.tooltip(),
            checks: self.mode_checks(),
            muted: self.muted,
            can_mute: self.mode != AssistantMode::Off,
            can_copy: self.last_answer.is_some(),
            usage: self.usage.clone(),
            icon: self.icon_kind(),
        }
    }

    /// Follow one event from the orchestrator.
    pub fn apply(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Ready => self.ready = true,
            UiEvent::State(state) => {
                self.state = state.clone();
                self.follow_up = false;
                self.prompt = None;
            }
            UiEvent::Prompt(text) => self.prompt = Some(text.clone()),
            UiEvent::FollowUp => {
                self.state = AssistantState::Idle;
                self.follow_up = true;
            }
            UiEvent::Mode(mode) => self.mode = *mode,
            UiEvent::Wake(status) => {
                // The wake word came back: its failure notice is out of date.
                if *status == WakeStatus::Listening
                    && self
                        .notice
                        .as_deref()
                        .is_some_and(|n| n.starts_with("Wake word"))
                {
                    self.notice = None;
                }
                self.wake = status.clone();
            }
            UiEvent::Transcript { text, .. } => {
                self.last = Some(text.clone());
                if self
                    .notice
                    .as_deref()
                    .is_some_and(|n| !is_persistent_notice(n))
                {
                    self.notice = None;
                }
            }
            UiEvent::LastExchange { user, assistant } => {
                self.last = Some(user.clone());
                self.last_answer = Some(assistant.clone()).filter(|a| !a.trim().is_empty());
            }
            UiEvent::Notice(text) => self.notice = Some(text.clone()),
            UiEvent::Task(line) => self.task.clone_from(line),
            UiEvent::AssistantDelta(_)
            | UiEvent::Level(_)
            | UiEvent::Reply(_)
            | UiEvent::Card(_)
            | UiEvent::Progress(_)
            | UiEvent::WakeAck
            | UiEvent::Quit => {}
        }
    }

    /// A conversation is running (or waiting for a follow-up): clicking the icon stops it.
    pub fn is_active(&self) -> bool {
        self.state != AssistantState::Idle || self.follow_up || self.prompt.is_some()
    }

    fn standing_by_text(&self) -> String {
        match (self.mode, &self.wake) {
            (AssistantMode::Off, _) => format!("{} is off", self.name),
            (AssistantMode::Wake | AssistantMode::Click, _) if self.muted => {
                "Microphone muted: click to talk".to_owned()
            }
            (AssistantMode::Wake, WakeStatus::Listening) => {
                format!("Listening for \u{201C}{}\u{201D}", self.wake_phrase)
            }
            (AssistantMode::Wake, WakeStatus::SettingUp) => {
                "Setting up wake word\u{2026}".to_owned()
            }
            (AssistantMode::Wake, WakeStatus::Unavailable(why)) => {
                format!("Wake word unavailable: {why}; click to talk")
            }
            _ => format!("Ready: click or press {}", self.hotkey_label),
        }
    }

    /// The status line at the top of the menu.
    pub fn status_text(&self) -> String {
        if !self.ready {
            return self
                .notice
                .clone()
                .unwrap_or_else(|| "Starting\u{2026}".to_owned());
        }
        if let Some(prompt) = &self.prompt {
            return prompt.clone();
        }
        if self.follow_up {
            return "Listening for a follow-up\u{2026}".to_owned();
        }
        match (&self.state, &self.notice) {
            (AssistantState::Idle | AssistantState::Error(_), Some(n)) => n.clone(),
            // A running background task is more interesting than "Listening for ...".
            (AssistantState::Idle, None) if self.task.is_some() => {
                self.task.clone().unwrap_or_default()
            }
            (AssistantState::Idle, None) => self.standing_by_text(),
            (state, _) => state.label(),
        }
    }

    /// Which icon to show.
    pub fn icon_kind(&self) -> IconKind {
        let standing_by = self.state == AssistantState::Idle && !self.follow_up;
        if self.ready && standing_by && self.notice.as_deref().is_some_and(is_persistent_notice) {
            IconKind::Error
        } else if self.ready && standing_by && self.mode == AssistantMode::Off {
            IconKind::Off
        } else if self.follow_up {
            IconKind::Listening
        } else {
            kind_for(&self.state)
        }
    }

    /// Which of [`MODES`] carries the checkmark.
    pub fn mode_checks(&self) -> [bool; 3] {
        MODES.map(|m| m == self.mode)
    }

    /// The "Last: ..." line.
    pub fn last_text(&self) -> String {
        match &self.last {
            Some(text) => format!(
                "Last: \u{201C}{}\u{201D}",
                truncate_chars(text, LAST_LINE_CHARS)
            ),
            None => "No conversation yet".to_owned(),
        }
    }

    /// Problems Emily already knows about, in plain words, for "Something wrong?": the wake
    /// word being down (with the fix) and unfinished setup.
    pub fn known_problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let (AssistantMode::Wake, WakeStatus::Unavailable(why)) = (self.mode, &self.wake) {
            out.push(crate::orchestrator::wake_down::message(why));
        }
        if let Some(n) = self.notice.as_deref().filter(|n| is_persistent_notice(n)) {
            out.push(n.to_owned());
        }
        out
    }

    /// Hover text of the icon.
    pub fn tooltip(&self) -> String {
        format!(
            "{} \u{2014} {}. Click to talk, right-click for the menu.",
            self.name,
            self.status_text()
        )
    }
}

/// The menu label of a mode.
fn mode_label(mode: AssistantMode, wake_phrase: &str) -> String {
    match mode {
        AssistantMode::Wake => format!("Wake word (\u{201C}{wake_phrase}\u{201D})"),
        AssistantMode::Click => "Click or hotkey only".to_owned(),
        AssistantMode::Off => "Off".to_owned(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MenuAction {
    Talk,
    SetMode(AssistantMode),
    OpenSettings,
    /// Pause or resume wake-word listening.
    ToggleMute,
    /// Put the last answer on the clipboard.
    CopyAnswer,
    /// Run the quick health check and open the log folder.
    Diagnose,
    Quit,
}

pub(crate) struct MenuIds {
    talk: MenuId,
    modes: [MenuId; 3],
    mute: MenuId,
    copy: MenuId,
    diagnose: MenuId,
    settings: MenuId,
    quit: MenuId,
}

impl MenuIds {
    pub(crate) fn action(&self, id: &MenuId) -> Option<MenuAction> {
        let fixed = [
            (&self.talk, MenuAction::Talk),
            (&self.settings, MenuAction::OpenSettings),
            (&self.mute, MenuAction::ToggleMute),
            (&self.copy, MenuAction::CopyAnswer),
            (&self.diagnose, MenuAction::Diagnose),
            (&self.quit, MenuAction::Quit),
        ];
        fixed
            .into_iter()
            .find_map(|(mine, action)| (mine == id).then_some(action))
            .or_else(|| {
                self.modes
                    .iter()
                    .zip(MODES)
                    .find_map(|(mine, mode)| (mine == id).then_some(MenuAction::SetMode(mode)))
            })
    }
}

fn icon_for(frame: &Frame) -> Result<Icon> {
    Icon::from_rgba(render_frame(frame, ICON_SIZE), ICON_SIZE, ICON_SIZE)
        .context("could not build the tray icon")
}

/// Time between two animation frames at `fps` frames per second.
fn frame_interval(fps: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1) / fps.max(1)
}

/// The menu-bar item and its menu. Main thread only.
pub(crate) struct TrayView {
    tray: TrayIcon,
    status: MenuItem,
    last: MenuItem,
    talk: MenuItem,
    mute: CheckMenuItem,
    copy: MenuItem,
    usage: MenuItem,
    mode_items: [CheckMenuItem; 3],
    pub(crate) ids: MenuIds,
    pub(crate) model: TrayModel,
    /// What the widgets show now, so a refresh only touches what changed.
    drawn: Option<Rendered>,
    kind: IconKind,
    /// When the current icon state began (the animation clock).
    since: Instant,
    /// The microphone level drawn by the listening halo.
    level: LevelFollower,
    shown_level: f32,
    /// When the next animation frame is due; `None` for still icons.
    pub(crate) next_frame: Option<Instant>,
}

impl TrayView {
    pub(crate) fn new(model: TrayModel) -> Result<Self> {
        let status = MenuItem::new("Starting\u{2026}", false, None);
        let talk = MenuItem::new("Talk now", true, None);
        let mode_items = MODES.map(|m| {
            CheckMenuItem::new(
                mode_label(m, &model.wake_phrase),
                true,
                m == model.mode,
                None,
            )
        });
        let mode_menu = Submenu::with_items(
            "Mode",
            true,
            &[&mode_items[0], &mode_items[1], &mode_items[2]],
        )
        .context("could not build the Mode menu")?;
        let last = MenuItem::new("No conversation yet", false, None);
        let mute = CheckMenuItem::new("Mute microphone", true, false, None);
        let copy = MenuItem::new("Copy last answer", false, None);
        let usage = MenuItem::new("Today: 0 tokens", false, None);
        let diagnose = MenuItem::new("Something wrong?", true, None);
        let settings = MenuItem::new("Settings\u{2026}", true, None);
        let quit = MenuItem::new(format!("Quit {}", model.name), true, None);
        let menu = Menu::new();
        let (sep1, sep2, sep3) = (
            PredefinedMenuItem::separator(),
            PredefinedMenuItem::separator(),
            PredefinedMenuItem::separator(),
        );
        menu.append_items(&[
            &status, &talk, &mode_menu, &mute, &sep1, &last, &copy, &usage, &sep2, &diagnose,
            &sep3, &settings, &quit,
        ])
        .context("could not build the tray menu")?;
        let ids = MenuIds {
            talk: talk.id().clone(),
            modes: [
                mode_items[0].id().clone(),
                mode_items[1].id().clone(),
                mode_items[2].id().clone(),
            ],
            mute: mute.id().clone(),
            copy: copy.id().clone(),
            diagnose: diagnose.id().clone(),
            settings: settings.id().clone(),
            quit: quit.id().clone(),
        };
        let kind = IconKind::Idle;
        let first = icon_for(&Frame::still(kind))?;
        let builder = TrayIconBuilder::new();
        // Template icons (macOS only) follow the menu bar's light/dark look; Windows draws the
        // icon as it is.
        #[cfg(target_os = "macos")]
        let builder = if kind.is_template() {
            builder.with_icon_templated(first)
        } else {
            builder.with_icon(first)
        };
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(first);
        let tray = builder
            .with_menu(Box::new(menu))
            // A click on the icon talks; the menu is a right-click away.
            .with_menu_on_left_click(false)
            .with_tooltip(model.name.clone())
            .build()
            .context("could not create the menu-bar icon")?;
        let mut view = Self {
            tray,
            status,
            last,
            talk,
            mute,
            copy,
            usage,
            mode_items,
            ids,
            model,
            drawn: None,
            kind,
            since: Instant::now(),
            level: LevelFollower::default(),
            shown_level: 0.0,
            next_frame: None,
        };
        view.refresh();
        Ok(view)
    }

    /// Bring every widget in line with the model. Only what changed since the last time is
    /// touched: each call into the menu is a round trip to AppKit.
    fn refresh(&mut self) {
        let now = self.model.render();
        let before = self.drawn.as_ref();
        if before.is_none_or(|d| d.status != now.status) {
            self.status.set_text(&now.status);
        }
        if before.is_none_or(|d| d.last != now.last) {
            self.last.set_text(&now.last);
        }
        if before.is_none_or(|d| d.talk != now.talk) {
            self.talk.set_text(&now.talk);
        }
        if before.is_none_or(|d| d.checks != now.checks) {
            for (item, checked) in self.mode_items.iter().zip(now.checks) {
                item.set_checked(checked);
            }
        }
        if before.is_none_or(|d| d.muted != now.muted) {
            self.mute.set_checked(now.muted);
        }
        if before.is_none_or(|d| d.can_mute != now.can_mute) {
            self.mute.set_enabled(now.can_mute);
        }
        if before.is_none_or(|d| d.can_copy != now.can_copy) {
            self.copy.set_enabled(now.can_copy);
        }
        if before.is_none_or(|d| d.usage != now.usage) {
            self.usage.set_text(&now.usage);
        }
        if before.is_none_or(|d| d.tooltip != now.tooltip)
            && let Err(e) = self.tray.set_tooltip(Some(now.tooltip.clone()))
        {
            tracing::debug!("could not set the tooltip: {e}");
        }
        let kind = now.icon;
        if kind != self.kind {
            self.kind = kind;
            let start = Instant::now();
            self.since = start;
            self.level.reset();
            self.shown_level = 0.0;
            self.draw_icon(&Frame::still(kind));
            self.next_frame = kind.fps().map(|fps| start + frame_interval(fps));
        }
        self.drawn = Some(now);
    }

    fn draw_icon(&self, frame: &Frame) {
        match icon_for(frame) {
            Ok(icon) => {
                #[cfg(target_os = "macos")]
                let result = if frame.kind.is_template() {
                    self.tray.set_icon_templated(Some(icon))
                } else {
                    self.tray.set_icon(Some(icon))
                };
                #[cfg(not(target_os = "macos"))]
                let result = self.tray.set_icon(Some(icon));
                if let Err(e) = result {
                    tracing::warn!("could not update the tray icon: {e}");
                }
            }
            Err(e) => tracing::warn!("{e:#}"),
        }
    }

    /// A new microphone level (about 15 a second); drawn by the next listening frame.
    pub(crate) fn on_level(&mut self, level: f32) {
        if self.kind == IconKind::Listening {
            self.shown_level = self.level.push(level);
        }
    }

    /// Draw the next animation frame if one is due.
    pub(crate) fn tick(&mut self, now: Instant) {
        let (Some(due), Some(fps)) = (self.next_frame, self.kind.fps()) else {
            return;
        };
        if now < due {
            return;
        }
        let frame = Frame {
            kind: self.kind,
            t: now.duration_since(self.since).as_secs_f32(),
            level: self.shown_level,
        };
        self.draw_icon(&frame);
        // Between microphone updates the halo settles instead of freezing.
        self.shown_level = self.level.decay();
        // Skip frames we were too late for rather than drawing them all at once.
        let step = frame_interval(fps);
        let mut next = due + step;
        while next <= now {
            next += step;
        }
        self.next_frame = Some(next);
    }

    pub(crate) fn apply(&mut self, event: &UiEvent) {
        if !affects_tray(event) {
            return;
        }
        self.model.apply(event);
        self.refresh();
    }

    pub(crate) fn set_notice(&mut self, notice: Option<String>) {
        self.model.notice = notice;
        self.refresh();
    }

    /// Show the menu-bar "Mute microphone" state.
    pub(crate) fn set_muted(&mut self, muted: bool) {
        self.model.muted = muted;
        self.refresh();
    }

    /// Put the checkmark back to what the model says (the menu flips it by itself on a click,
    /// also when the click was ignored).
    pub(crate) fn resync_mute(&self) {
        self.mute.set_checked(self.model.muted);
    }

    /// Show the token line ("Today: 12.3k tokens").
    pub(crate) fn set_usage(&mut self, line: String) {
        self.model.usage = line;
        self.refresh();
    }

    pub(crate) fn set_config(&mut self, cfg: &Config) {
        self.model.hotkey_label = pretty_hotkey(&cfg.hotkey.key);
        self.model.wake_phrase = title_case(&cfg.assistant.wake_phrase);
        self.mode_items[0].set_text(mode_label(AssistantMode::Wake, &self.model.wake_phrase));
        self.refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(mode: AssistantMode) -> TrayModel {
        let mut cfg = Config::default();
        cfg.assistant.mode = mode;
        let mut m = TrayModel::new(&cfg, None);
        m.apply(&UiEvent::Ready);
        m
    }

    #[test]
    fn hotkey_parsing_and_fallback() {
        let (key, warning) = parse_hotkey("Alt+Space");
        assert!(warning.is_none());
        assert_eq!(key.id(), default_hotkey().id());

        let (key, warning) = parse_hotkey("Cmd+Shift+K");
        assert!(warning.is_none());
        assert_ne!(key.id(), default_hotkey().id());

        let (key, warning) = parse_hotkey("not a hotkey at all");
        assert_eq!(key.id(), default_hotkey().id());
        assert!(warning.expect("warning").contains("Alt+Space"));
    }

    #[test]
    fn hotkey_labels_use_mac_symbols() {
        assert_eq!(pretty_hotkey("Alt+Space"), "⌥Space");
        assert_eq!(pretty_hotkey("Cmd+Shift+K"), "⌘⇧K");
        assert_eq!(pretty_hotkey("ctrl + option + F5"), "⌃⌥F5");
    }

    #[test]
    fn wake_phrases_are_title_cased() {
        assert_eq!(title_case("hey emily"), "Hey Emily");
        assert_eq!(title_case("  ok   computer "), "Ok Computer");
        assert_eq!(title_case(""), "");
    }

    #[test]
    fn only_setup_notices_persist() {
        assert!(is_persistent_notice("Setup needed: speech model"));
        assert!(!is_persistent_notice("Config reloaded."));
    }

    #[test]
    fn a_running_background_task_shows_in_the_status_line() {
        let mut m = TrayModel::new(&Config::default(), None);
        m.apply(&UiEvent::Ready);
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        let standing_by = m.status_text();
        m.apply(&UiEvent::Task(Some(
            "Working on: chess program, 2 min".into(),
        )));
        assert_eq!(m.status_text(), "Working on: chess program, 2 min");
        // The conversation's own states take over while it runs, and it does not make the
        // icon look busy or the Talk item say Stop.
        m.apply(&UiEvent::State(AssistantState::Listening));
        assert_ne!(m.status_text(), "Working on: chess program, 2 min");
        m.apply(&UiEvent::State(AssistantState::Idle));
        assert_eq!(m.status_text(), "Working on: chess program, 2 min");
        assert!(!m.is_active());
        // A notice (a result, a reload message) outranks it; clearing the task restores standby.
        m.apply(&UiEvent::Notice("Config reloaded.".into()));
        assert_eq!(m.status_text(), "Config reloaded.");
        m.apply(&UiEvent::Task(None));
        m.notice = None;
        assert_eq!(m.status_text(), standing_by);
        assert!(affects_tray(&UiEvent::Task(None)));
    }

    #[test]
    fn muting_shows_in_the_status_and_the_last_answer_can_be_copied() {
        let mut m = model(AssistantMode::Wake);
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        assert!(!m.render().can_copy);
        m.muted = true;
        assert_eq!(m.status_text(), "Microphone muted: click to talk");
        assert!(m.render().muted && m.render().can_mute);
        assert!(!model(AssistantMode::Off).render().can_mute);
        // Click-only mode still has follow-ups and talking over a reply to mute.
        let mut click = model(AssistantMode::Click);
        click.muted = true;
        assert_eq!(click.status_text(), "Microphone muted: click to talk");
        m.apply(&UiEvent::LastExchange {
            user: "hi".into(),
            assistant: "Hello there".into(),
        });
        assert!(m.render().can_copy);
        assert_eq!(m.last_answer.as_deref(), Some("Hello there"));
        m.apply(&UiEvent::LastExchange {
            user: "hi".into(),
            assistant: "  ".into(),
        });
        assert!(!m.render().can_copy);
    }

    #[test]
    fn known_problems_name_the_wake_word_and_unfinished_setup() {
        let mut m = model(AssistantMode::Wake);
        assert!(m.known_problems().is_empty());
        m.apply(&UiEvent::Wake(WakeStatus::Unavailable(
            "no microphone found".into(),
        )));
        m.apply(&UiEvent::Notice("Setup needed: a key".into()));
        let found = m.known_problems();
        assert_eq!(found.len(), 2);
        assert!(found[0].contains("Plug in a microphone"), "{found:?}");
        assert_eq!(found[1], "Setup needed: a key");
        m.mode = AssistantMode::Click;
        assert_eq!(m.known_problems().len(), 1);
    }

    #[test]
    fn the_status_line_while_starting() {
        let m = TrayModel::new(&Config::default(), None);
        assert_eq!(m.status_text(), "Starting…");
        let m = TrayModel::new(&Config::default(), Some("Startup failed: x".into()));
        assert_eq!(m.status_text(), "Startup failed: x");
    }

    #[test]
    fn standing_by_says_what_will_wake_emily() {
        let mut m = model(AssistantMode::Wake);
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        assert_eq!(m.status_text(), "Listening for \u{201C}Hey Emily\u{201D}");
        m.apply(&UiEvent::Wake(WakeStatus::SettingUp));
        assert_eq!(m.status_text(), "Setting up wake word…");
        m.apply(&UiEvent::Wake(WakeStatus::Unavailable(
            "microphone access denied".into(),
        )));
        assert_eq!(
            m.status_text(),
            "Wake word unavailable: microphone access denied; click to talk"
        );
        // Before the detector reports, it reads like click mode.
        m.apply(&UiEvent::Wake(WakeStatus::NotUsed));
        assert_eq!(m.status_text(), "Ready: click or press ⌥Space");

        let m = model(AssistantMode::Click);
        assert_eq!(m.status_text(), "Ready: click or press ⌥Space");
        let m = model(AssistantMode::Off);
        assert_eq!(m.status_text(), "Emily is off");
    }

    #[test]
    fn the_menu_shows_the_configured_name() {
        let m = TrayModel::new(&Config::default(), None);
        assert_eq!(m.name, "Emily");
        assert!(
            m.tooltip().starts_with("Emily \u{2014} "),
            "{}",
            m.tooltip()
        );
        let mut cfg = Config::default();
        cfg.agent.name = "Nova".into();
        cfg.assistant.mode = AssistantMode::Off;
        let mut m = TrayModel::new(&cfg, None);
        m.apply(&UiEvent::Ready);
        assert_eq!(m.status_text(), "Nova is off");
        assert!(m.tooltip().starts_with("Nova \u{2014} Nova is off"));
    }

    #[test]
    fn a_custom_wake_phrase_is_shown() {
        let mut cfg = Config::default();
        cfg.assistant.wake_phrase = "ok computer".into();
        let mut m = TrayModel::new(&cfg, None);
        m.apply(&UiEvent::Ready);
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        assert_eq!(m.status_text(), "Listening for \u{201C}Ok Computer\u{201D}");
        assert_eq!(
            mode_label(AssistantMode::Wake, &m.wake_phrase),
            "Wake word (\u{201C}Ok Computer\u{201D})"
        );
    }

    #[test]
    fn activity_replaces_the_standing_by_text() {
        let mut m = model(AssistantMode::Wake);
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        m.apply(&UiEvent::State(AssistantState::Listening));
        assert_eq!(m.status_text(), "Listening…");
        m.apply(&UiEvent::State(AssistantState::Thinking {
            tool: Some("weather".into()),
        }));
        assert_eq!(m.status_text(), "Using weather…");
        m.apply(&UiEvent::State(AssistantState::Speaking));
        assert_eq!(m.status_text(), "Speaking…");
        m.apply(&UiEvent::FollowUp);
        assert_eq!(m.status_text(), "Listening for a follow-up…");
        m.apply(&UiEvent::State(AssistantState::Idle));
        assert_eq!(m.status_text(), "Listening for \u{201C}Hey Emily\u{201D}");
    }

    #[test]
    fn a_recovered_wake_word_clears_its_own_failure_notice_only() {
        let mut m = model(AssistantMode::Wake);
        m.apply(&UiEvent::Wake(WakeStatus::Unavailable(
            "no microphone found".into(),
        )));
        m.apply(&UiEvent::Notice(
            "Wake word unavailable: no microphone found. Click to talk instead.".into(),
        ));
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        assert_eq!(m.status_text(), "Listening for \u{201C}Hey Emily\u{201D}");
        // Other notices stay.
        m.apply(&UiEvent::Notice("Setup needed: key".into()));
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        assert_eq!(m.status_text(), "Setup needed: key");
    }

    #[test]
    fn notices_show_while_standing_by_but_never_hide_activity() {
        let mut m = model(AssistantMode::Click);
        m.apply(&UiEvent::Notice("Config reloaded.".into()));
        assert_eq!(m.status_text(), "Config reloaded.");
        m.apply(&UiEvent::State(AssistantState::Listening));
        assert_eq!(m.status_text(), "Listening…");
        // The next transcript clears an ordinary notice, not a setup one.
        m.apply(&UiEvent::Transcript {
            text: "hi".into(),
            confidence: 0.9,
            language: None,
        });
        m.apply(&UiEvent::State(AssistantState::Idle));
        assert_eq!(m.status_text(), "Ready: click or press ⌥Space");
        m.apply(&UiEvent::Notice("Setup needed: key".into()));
        m.apply(&UiEvent::Transcript {
            text: "hi".into(),
            confidence: 0.9,
            language: None,
        });
        assert_eq!(m.status_text(), "Setup needed: key");
    }

    #[test]
    fn mode_checkmarks_are_radio_style() {
        let mut m = model(AssistantMode::Wake);
        assert_eq!(m.mode_checks(), [true, false, false]);
        m.apply(&UiEvent::Mode(AssistantMode::Click));
        assert_eq!(m.mode_checks(), [false, true, false]);
        m.apply(&UiEvent::Mode(AssistantMode::Off));
        assert_eq!(m.mode_checks(), [false, false, true]);
        for mode in MODES {
            m.apply(&UiEvent::Mode(mode));
            assert_eq!(m.mode_checks().iter().filter(|c| **c).count(), 1);
        }
    }

    #[test]
    fn mode_labels() {
        assert_eq!(
            mode_label(AssistantMode::Wake, "Hey Emily"),
            "Wake word (\u{201C}Hey Emily\u{201D})"
        );
        assert_eq!(
            mode_label(AssistantMode::Click, "x"),
            "Click or hotkey only"
        );
        assert_eq!(mode_label(AssistantMode::Off, "x"), "Off");
    }

    #[test]
    fn the_icon_follows_state_mode_and_notices() {
        let mut m = model(AssistantMode::Wake);
        assert_eq!(m.icon_kind(), IconKind::Idle);
        m.apply(&UiEvent::State(AssistantState::Listening));
        assert_eq!(m.icon_kind(), IconKind::Listening);
        m.apply(&UiEvent::FollowUp);
        assert_eq!(m.icon_kind(), IconKind::Listening, "the microphone is open");
        m.apply(&UiEvent::State(AssistantState::Idle));
        assert_eq!(m.icon_kind(), IconKind::Idle);
        m.apply(&UiEvent::Notice("Setup needed: key".into()));
        assert_eq!(m.icon_kind(), IconKind::Error);

        let m = model(AssistantMode::Off);
        assert_eq!(m.icon_kind(), IconKind::Off);
        let mut m = TrayModel::new(&Config::default(), None);
        m.mode = AssistantMode::Off;
        assert_eq!(m.icon_kind(), IconKind::Idle, "not off until it has loaded");
    }

    #[test]
    fn clicking_the_icon_stops_whatever_is_going_on() {
        let mut m = model(AssistantMode::Wake);
        assert!(!m.is_active());
        for state in [
            AssistantState::Listening,
            AssistantState::Transcribing,
            AssistantState::Thinking { tool: None },
            AssistantState::Speaking,
        ] {
            m.apply(&UiEvent::State(state));
            assert!(m.is_active());
        }
        m.apply(&UiEvent::FollowUp);
        assert!(m.is_active());
        m.apply(&UiEvent::State(AssistantState::Idle));
        assert!(!m.is_active());
    }

    #[test]
    fn the_last_line_is_quoted_and_truncated() {
        let mut m = model(AssistantMode::Wake);
        assert_eq!(m.last_text(), "No conversation yet");
        m.apply(&UiEvent::LastExchange {
            user: "what is the weather".into(),
            assistant: "Sunny.".into(),
        });
        assert_eq!(m.last_text(), "Last: \u{201C}what is the weather\u{201D}");
        m.apply(&UiEvent::LastExchange {
            user: "x".repeat(200),
            assistant: String::new(),
        });
        assert!(m.last_text().chars().count() < 80);
        assert!(m.last_text().contains('…'));
    }

    #[test]
    fn the_tooltip_explains_the_click() {
        let m = model(AssistantMode::Click);
        let tip = m.tooltip();
        assert!(
            tip.contains("Click to talk") && tip.contains("right-click"),
            "{tip}"
        );
    }

    #[test]
    fn the_wake_word_download_status_is_accurate() {
        let mut m = model(AssistantMode::Wake);
        m.apply(&UiEvent::Wake(WakeStatus::Unavailable(
            "download failed, retrying".into(),
        )));
        assert_eq!(
            m.status_text(),
            "Wake word unavailable: download failed, retrying; click to talk"
        );
    }

    #[test]
    fn level_reply_and_streamed_text_do_not_touch_the_menu() {
        for event in [
            UiEvent::Level(0.4),
            UiEvent::Reply("It is noon.".into()),
            UiEvent::AssistantDelta("It is".into()),
            UiEvent::WakeAck,
        ] {
            assert!(!affects_tray(&event), "{event:?}");
        }
        for event in [
            UiEvent::Ready,
            UiEvent::State(AssistantState::Speaking),
            UiEvent::FollowUp,
            UiEvent::Mode(AssistantMode::Off),
            UiEvent::Wake(WakeStatus::Listening),
            UiEvent::Notice("x".into()),
            UiEvent::Prompt("Say it".into()),
            UiEvent::LastExchange {
                user: "a".into(),
                assistant: "b".into(),
            },
        ] {
            assert!(affects_tray(&event), "{event:?}");
        }
    }

    #[test]
    fn events_that_do_not_matter_leave_the_rendered_menu_identical() {
        let mut m = model(AssistantMode::Wake);
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        m.apply(&UiEvent::State(AssistantState::Listening));
        let before = m.render();
        for event in [
            UiEvent::Level(0.9),
            UiEvent::Reply("hello".into()),
            UiEvent::AssistantDelta("hel".into()),
        ] {
            m.apply(&event);
            assert_eq!(m.render(), before, "{event:?}");
        }
        m.apply(&UiEvent::State(AssistantState::Speaking));
        assert_ne!(m.render(), before);
        assert_eq!(m.render().talk, "Stop");
    }

    #[test]
    fn training_shows_its_prompt_and_can_be_stopped_by_a_click() {
        let mut m = model(AssistantMode::Wake);
        m.apply(&UiEvent::Wake(WakeStatus::Listening));
        let prompt = "Say \u{201C}Hey Emily\u{201D} now\u{2026} (2/3)";
        m.apply(&UiEvent::Prompt(prompt.into()));
        assert_eq!(m.status_text(), prompt);
        assert!(m.is_active(), "the icon now stops it");
        assert_eq!(m.render().talk, "Stop");
        // Back to standby when it ends.
        m.apply(&UiEvent::State(AssistantState::Idle));
        assert!(!m.is_active());
        assert_eq!(m.status_text(), "Listening for \u{201C}Hey Emily\u{201D}");
    }
}
