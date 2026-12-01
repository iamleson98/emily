//! The menu-bar shell: tao event loop, tray icon, menu, global hotkey and the overlay.
//!
//! macOS requires all of this on the main thread, so the event loop lives here and the
//! orchestrator runs on the tokio runtime. They talk through an [`InputSender`] (shell to
//! orchestrator) and an `EventLoopProxy` (orchestrator to shell). Hotkey events go straight from
//! the hotkey callback to the orchestrator, stamped with the time of the key event.
//!
//! What the menu shows is decided by [`TrayModel`], a plain struct fed with [`UiEvent`]s, so the
//! status line, the icon and the checkmarks are unit-tested without a menu bar.

use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use emily_core::config::AssistantMode;
use emily_core::{AssistantState, Config};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
#[cfg(target_os = "macos")]
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::cli::{Ctx, RunArgs, config_cmd, login_item};
use crate::gui::tasks::Backend;
use crate::gui::{Gui, GuiKind, GuiMsg};
use crate::icon::{Frame, ICON_SIZE, IconKind, LevelFollower, kind_for, render_frame};
use crate::orchestrator::{Input, InputSender, Orchestrator, input_channel, spawn_signal_handler};
use crate::overlay::Overlay;
use crate::platform;
use crate::runtime::{Needs, Runtime, memory_dir};
use crate::ui::{UiEvent, UiSink, WakeStatus, truncate_chars};

/// Longest "Last: ..." line shown in the menu.
const LAST_LINE_CHARS: usize = 60;

/// Everything the main-thread event loop can be woken with.
#[derive(Debug)]
enum TrayEvent {
    Ui(UiEvent),
    Menu(MenuEvent),
    /// The menu-bar icon itself was clicked.
    Icon(TrayIconEvent),
    /// Something (the overlay page) wants the loop to run once.
    Wake,
    /// The Setup or Settings window (or its background work) wants something done.
    Gui(GuiMsg),
    /// Read the config file again and apply it (after the Settings window saved).
    ReloadConfig,
}

/// Forwards orchestrator events to the main thread.
struct ProxyUi(Mutex<EventLoopProxy<TrayEvent>>);

impl UiSink for ProxyUi {
    fn emit(&self, event: UiEvent) {
        // Streamed reply text is only for the terminal; the tray never shows it.
        if matches!(event, UiEvent::AssistantDelta(_)) {
            return;
        }
        let proxy = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = proxy.send_event(TrayEvent::Ui(event));
    }
}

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
    /// Trust mode (`agent.trust`) is on: the menu's switch is ticked.
    pub trust: bool,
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
            trust: cfg.agent.trust,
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
            UiEvent::LastExchange { user, .. } => self.last = Some(user.clone()),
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
enum MenuAction {
    Talk,
    SetMode(AssistantMode),
    TrainWake,
    OpenSetup,
    OpenSettings,
    OpenWorkspace,
    OpenMemory,
    EditConfig,
    ReloadConfig,
    ToggleTrust,
    ToggleLogin,
    Quit,
}

struct MenuIds {
    talk: MenuId,
    modes: [MenuId; 3],
    train: MenuId,
    setup: MenuId,
    settings: MenuId,
    workspace: MenuId,
    memory: MenuId,
    edit: MenuId,
    reload: MenuId,
    trust: MenuId,
    login: MenuId,
    quit: MenuId,
}

impl MenuIds {
    fn action(&self, id: &MenuId) -> Option<MenuAction> {
        let fixed = [
            (&self.talk, MenuAction::Talk),
            (&self.train, MenuAction::TrainWake),
            (&self.setup, MenuAction::OpenSetup),
            (&self.settings, MenuAction::OpenSettings),
            (&self.workspace, MenuAction::OpenWorkspace),
            (&self.memory, MenuAction::OpenMemory),
            (&self.edit, MenuAction::EditConfig),
            (&self.reload, MenuAction::ReloadConfig),
            (&self.trust, MenuAction::ToggleTrust),
            (&self.login, MenuAction::ToggleLogin),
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
struct TrayView {
    tray: TrayIcon,
    status: MenuItem,
    last: MenuItem,
    talk: MenuItem,
    mode_items: [CheckMenuItem; 3],
    trust: CheckMenuItem,
    login: CheckMenuItem,
    ids: MenuIds,
    model: TrayModel,
    /// What the widgets show now, so a refresh only touches what changed.
    drawn: Option<Rendered>,
    kind: IconKind,
    /// When the current icon state began (the animation clock).
    since: Instant,
    /// The microphone level drawn by the listening halo.
    level: LevelFollower,
    shown_level: f32,
    /// When the next animation frame is due; `None` for still icons.
    next_frame: Option<Instant>,
}

impl TrayView {
    fn new(model: TrayModel) -> Result<Self> {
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
        let train = MenuItem::new("Train Wake Word for My Voice\u{2026}", true, None);
        let settings = MenuItem::new("Settings\u{2026}", true, None);
        let setup = MenuItem::new("Setup\u{2026}", true, None);
        let workspace = MenuItem::new("Open Workspace", true, None);
        let memory = MenuItem::new("Open Memory", true, None);
        let edit = MenuItem::new("Edit Config", true, None);
        let reload = MenuItem::new("Reload Config", true, None);
        let trust = CheckMenuItem::new(TRUST_LABEL, true, model.trust, None);
        let login = CheckMenuItem::new("Start at Login", true, login_item::is_enabled(), None);
        let quit = MenuItem::new(format!("Quit {}", model.name), true, None);
        let menu = Menu::new();
        let (sep1, sep2, sep3) = (
            PredefinedMenuItem::separator(),
            PredefinedMenuItem::separator(),
            PredefinedMenuItem::separator(),
        );
        menu.append_items(&[
            &status, &talk, &mode_menu, &train, &sep1, &last, &sep2, &settings, &setup, &workspace,
            &memory, &edit, &reload, &trust, &login, &sep3, &quit,
        ])
        .context("could not build the tray menu")?;
        let ids = MenuIds {
            talk: talk.id().clone(),
            modes: [
                mode_items[0].id().clone(),
                mode_items[1].id().clone(),
                mode_items[2].id().clone(),
            ],
            train: train.id().clone(),
            setup: setup.id().clone(),
            settings: settings.id().clone(),
            workspace: workspace.id().clone(),
            memory: memory.id().clone(),
            edit: edit.id().clone(),
            reload: reload.id().clone(),
            trust: trust.id().clone(),
            login: login.id().clone(),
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
            mode_items,
            trust,
            login,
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
    fn on_level(&mut self, level: f32) {
        if self.kind == IconKind::Listening {
            self.shown_level = self.level.push(level);
        }
    }

    /// Draw the next animation frame if one is due.
    fn tick(&mut self, now: Instant) {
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

    fn apply(&mut self, event: &UiEvent) {
        if !affects_tray(event) {
            return;
        }
        self.model.apply(event);
        self.refresh();
    }

    fn set_notice(&mut self, notice: Option<String>) {
        self.model.notice = notice;
        self.refresh();
    }

    fn set_config(&mut self, cfg: &Config) {
        self.trust.set_checked(cfg.agent.trust);
        self.model.trust = cfg.agent.trust;
        self.model.hotkey_label = pretty_hotkey(&cfg.hotkey.key);
        self.model.wake_phrase = title_case(&cfg.assistant.wake_phrase);
        self.mode_items[0].set_text(mode_label(AssistantMode::Wake, &self.model.wake_phrase));
        self.refresh();
    }

    fn sync_login_item(&self) {
        self.login.set_checked(login_item::is_enabled());
    }
}

/// The tray's trust switch, in plain words.
const TRUST_LABEL: &str = "Do What I Say Without Asking";

/// Flip trust mode in the config file at `path` (`current` is what it says now) and return the
/// new value. Only `agent.trust` is written; the user's comments and the rest stay.
fn toggled_trust(path: &std::path::Path, current: bool) -> Result<bool> {
    let wanted = !current;
    crate::gui::settings::save_trust(path, wanted)?;
    Ok(wanted)
}

fn open_workspace(cfg: &Config) {
    let dir = cfg.workspace_dir();
    match std::fs::create_dir_all(&dir) {
        Ok(()) => platform::open_detached(&dir, false),
        Err(e) => tracing::warn!("could not create {}: {e}", dir.display()),
    }
}

fn open_memory_folder() {
    match memory_dir() {
        Ok(dir) => match std::fs::create_dir_all(&dir) {
            Ok(()) => platform::open_detached(&dir, false),
            Err(e) => tracing::warn!("could not create {}: {e}", dir.display()),
        },
        Err(e) => tracing::warn!("{e:#}"),
    }
}

fn edit_config(path: &std::path::Path) {
    match config_cmd::ensure_exists(path) {
        Ok(()) => platform::open_detached(path, true),
        Err(e) => tracing::warn!("{e:#}"),
    }
}

/// Run the menu-bar app. Does not return until Emily quits.
///
/// `rt` is kept alive for the life of the process (the event loop never returns).
pub fn run(rt: tokio::runtime::Runtime, ctx: Ctx, args: RunArgs) -> Result<()> {
    let cfg = ctx.load_config()?;
    let (hotkey, hotkey_warning) = parse_hotkey(&cfg.hotkey.key);
    if let Some(w) = &hotkey_warning {
        tracing::warn!("{w}");
    }

    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut event_loop = EventLoopBuilder::<TrayEvent>::with_user_event().build();
    // A menu-bar app: no Dock icon (macOS only; Windows has just the tray icon).
    #[cfg(target_os = "macos")]
    event_loop.set_activation_policy(ActivationPolicy::Accessory);
    let proxy = event_loop.create_proxy();

    let (inputs, receiver) = input_channel();
    let ui: Arc<dyn UiSink> = Arc::new(ProxyUi(Mutex::new(proxy.clone())));

    {
        let proxy = Mutex::new(proxy.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            let proxy = proxy.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = proxy.send_event(TrayEvent::Menu(event));
        })));
    }
    {
        let proxy = Mutex::new(proxy.clone());
        TrayIconEvent::set_event_handler(Some(move |event| {
            let proxy = proxy.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = proxy.send_event(TrayEvent::Icon(event));
        }));
    }

    // The hotkey: registered on the main thread; callbacks go straight to the orchestrator.
    let hotkey_id = Arc::new(AtomicU32::new(hotkey.id()));
    {
        let inputs = inputs.clone();
        let hotkey_id = Arc::clone(&hotkey_id);
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.id() != hotkey_id.load(Ordering::Relaxed) {
                return;
            }
            inputs.send(match event.state() {
                HotKeyState::Pressed => Input::HotkeyDown,
                HotKeyState::Released => Input::HotkeyUp,
            });
        }));
    }
    let manager = match GlobalHotKeyManager::new() {
        Ok(m) => Some(m),
        Err(e) => {
            tracing::error!("global hotkeys are unavailable: {e}");
            None
        }
    };
    let mut hotkey_notice = hotkey_warning;
    let mut current_hotkey = hotkey;
    if let Some(m) = &manager
        && let Err(e) = m.register(hotkey)
    {
        tracing::error!("could not register the hotkey: {e}");
        hotkey_notice = Some(format!(
            "Could not register the hotkey ({e}); use the Talk menu item."
        ));
    }

    // The orchestrator, on the tokio runtime. Components load in the background while the
    // menu-bar icon is already visible.
    let config_path = ctx.config_path.clone();
    let startup_cfg = Arc::new(cfg.clone());
    let finished = Arc::new(Finished::default());
    let orchestrator = {
        let ui = Arc::clone(&ui);
        let inputs_for_signals = inputs.clone();
        rt.spawn(async move {
            spawn_signal_handler(inputs_for_signals);
            match Runtime::build(startup_cfg, Needs::VOICE).await {
                Ok(runtime) => {
                    Orchestrator::new(
                        runtime,
                        Arc::clone(&ui),
                        receiver,
                        config_path,
                        Needs::VOICE,
                    )
                    .run()
                    .await;
                }
                Err(e) => {
                    tracing::error!("start-up failed: {e:#}");
                    ui.emit(UiEvent::Notice(format!("Startup failed: {e:#}")));
                }
            }
        })
    };
    {
        // However the orchestrator ends, the menu-bar app must not linger.
        let ui = Arc::clone(&ui);
        let finished = Arc::clone(&finished);
        rt.spawn(async move {
            let _ = orchestrator.await;
            finished.set();
            ui.emit(UiEvent::Quit);
        });
    }

    let with_tray = !args.no_tray;
    let config_path = ctx.config_path.clone();
    let mut view: Option<TrayView> = None;
    let mut ready = false;
    let mut cfg = cfg;
    let mut overlay = {
        let wake_proxy = Mutex::new(proxy.clone());
        Overlay::new(
            cfg.assistant.overlay,
            inputs.clone(),
            Arc::new(move || {
                let proxy = wake_proxy.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = proxy.send_event(TrayEvent::Wake);
            }),
        )
    };

    let mut gui = {
        let gui_proxy = Mutex::new(proxy.clone());
        let send: Arc<dyn Fn(GuiMsg) + Send + Sync> = Arc::new(move |msg| {
            let proxy = gui_proxy.lock().unwrap_or_else(PoisonError::into_inner);
            // A saved setting is a reload of the config, like the menu's "Reload Config".
            let _ = proxy.send_event(match msg {
                GuiMsg::ConfigSaved => TrayEvent::ReloadConfig,
                other => TrayEvent::Gui(other),
            });
        });
        let state_dir = emily_core::paths::data_dir().unwrap_or_default();
        Gui::new(Arc::new(Backend::new(
            rt.handle().clone(),
            config_path.clone(),
            state_dir,
            send,
        )))
    };

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        let _keep_alive = &rt;
        let now = Instant::now();
        match event {
            Event::LoopDestroyed => {
                // macOS is quitting the app (System Settings' "Quit & Reopen" after a privacy
                // switch, log out, `quit app`): AppKit calls `exit` right after this returns.
                // Shut down properly first, or the speech model's GPU library aborts in `exit`.
                if !finished.is_set() {
                    tracing::info!("macOS asked Emily to quit; shutting down first");
                    let asked = inputs.send(Input::Shutdown);
                    if !(asked && finished.wait(QUIT_BUDGET)) {
                        tracing::warn!("shutdown did not finish in time; leaving at once");
                        leave_now();
                    }
                }
                return;
            }
            Event::NewEvents(StartCause::Init) if with_tray => {
                let model = TrayModel::new(&cfg, hotkey_notice.take());
                match TrayView::new(model) {
                    Ok(v) => view = Some(v),
                    Err(e) => tracing::error!("{e:#}"),
                }
                // First run (no key, or models missing): the Setup window opens by itself.
                gui.backend().check_first_run();
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                gui.window_closed(window_id);
            }
            Event::UserEvent(TrayEvent::Gui(msg)) => match msg {
                GuiMsg::Script(kind, script) => gui.eval(kind, &script),
                GuiMsg::Close(kind) => gui.close(kind),
                GuiMsg::OpenSetup(step) => {
                    let backend = Arc::clone(gui.backend());
                    if let Some(step) = &step {
                        gui.eval(
                            GuiKind::Setup,
                            &crate::gui::protocol::event_script(
                                "goto",
                                &serde_json::json!({ "step": step }),
                            ),
                        );
                    }
                    backend.set_start_at(step);
                    if let Err(e) = gui.open(target, GuiKind::Setup) {
                        tracing::error!("{e:#}");
                    }
                }
                // Turned into `TrayEvent::ReloadConfig` before it gets here.
                GuiMsg::ConfigSaved => {}
            },
            Event::UserEvent(TrayEvent::Ui(event)) => {
                match &event {
                    UiEvent::Quit => {
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                    UiEvent::Ready => ready = true,
                    _ => {}
                }
                overlay.handle(target, &event, now);
                if let Some(v) = view.as_mut() {
                    if let UiEvent::Level(level) = event {
                        v.on_level(level);
                    }
                    v.apply(&event);
                }
            }
            Event::UserEvent(TrayEvent::Icon(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            })) => {
                // Like clicking Siri: starts a conversation, or ends the one in progress.
                if let Some(v) = view.as_ref() {
                    inputs.send(if v.model.is_active() {
                        Input::Cancel
                    } else {
                        Input::Toggle
                    });
                }
            }
            Event::UserEvent(event @ (TrayEvent::Menu(_) | TrayEvent::ReloadConfig)) => {
                let Some(v) = view.as_mut() else { return };
                let mut action = match &event {
                    TrayEvent::Menu(menu) => v.ids.action(&menu.id),
                    _ => Some(MenuAction::ReloadConfig),
                };
                // Trust mode: write the new value into the config file (comments stay), then
                // reload it like "Reload Config" does.
                if action == Some(MenuAction::ToggleTrust) {
                    action = match toggled_trust(&config_path, cfg.agent.trust) {
                        Ok(_) => Some(MenuAction::ReloadConfig),
                        Err(e) => {
                            v.set_notice(Some(format!("Could not change trust mode: {e:#}")));
                            // The menu flipped the tick by itself: put it back.
                            v.trust.set_checked(cfg.agent.trust);
                            None
                        }
                    };
                }
                match action {
                    Some(MenuAction::Talk) => {
                        inputs.send(if v.model.is_active() {
                            Input::Cancel
                        } else {
                            Input::Toggle
                        });
                    }
                    Some(MenuAction::SetMode(mode)) => {
                        if ready {
                            inputs.send(Input::SetMode(mode));
                            // Show the choice at once; the orchestrator confirms it.
                            v.apply(&UiEvent::Mode(mode));
                        } else {
                            v.set_notice(Some(format!(
                                "{} is still starting; try again in a moment.",
                                v.model.name
                            )));
                        }
                    }
                    Some(MenuAction::TrainWake) => {
                        if ready {
                            inputs.send(Input::TrainWake);
                        } else {
                            v.set_notice(Some(format!(
                                "{} is still starting; try again in a moment.",
                                v.model.name
                            )));
                        }
                    }
                    Some(MenuAction::OpenSetup) => {
                        gui.backend().set_start_at(None);
                        if let Err(e) = gui.open(target, GuiKind::Setup) {
                            v.set_notice(Some(format!("Could not open Setup: {e:#}")));
                        }
                    }
                    Some(MenuAction::OpenSettings) => {
                        if let Err(e) = gui.open(target, GuiKind::Settings) {
                            v.set_notice(Some(format!("Could not open Settings: {e:#}")));
                        }
                    }
                    Some(MenuAction::OpenWorkspace) => open_workspace(&cfg),
                    Some(MenuAction::OpenMemory) => open_memory_folder(),
                    Some(MenuAction::EditConfig) => edit_config(&config_path),
                    Some(MenuAction::ToggleLogin) => {
                        let enable = !login_item::is_enabled();
                        match login_item::set_enabled(enable) {
                            Ok(()) => {}
                            Err(e) => v.set_notice(Some(format!("Start at Login failed: {e:#}"))),
                        }
                        v.sync_login_item();
                    }
                    Some(MenuAction::ReloadConfig) => match Config::load_from(&config_path) {
                        Ok(new_cfg) => {
                            if new_cfg.hotkey.key != cfg.hotkey.key
                                && let Some(m) = &manager
                            {
                                let (new_key, warning) = parse_hotkey(&new_cfg.hotkey.key);
                                let _ = m.unregister(current_hotkey);
                                match m.register(new_key) {
                                    Ok(()) => {
                                        current_hotkey = new_key;
                                        hotkey_id.store(new_key.id(), Ordering::Relaxed);
                                    }
                                    Err(e) => {
                                        tracing::error!("could not register the new hotkey: {e}");
                                        let _ = m.register(current_hotkey);
                                    }
                                }
                                if let Some(w) = warning {
                                    v.set_notice(Some(w));
                                }
                            }
                            overlay.set_enabled(new_cfg.assistant.overlay);
                            v.set_config(&new_cfg);
                            v.sync_login_item();
                            cfg = new_cfg;
                            inputs.send(Input::ReloadConfig);
                        }
                        Err(e) => v.set_notice(Some(format!("Config error: {e}"))),
                    },
                    // Turned into a reload above.
                    Some(MenuAction::ToggleTrust) => {}
                    Some(MenuAction::Quit) => quit(&inputs, ready, v, control_flow),
                    None => {}
                }
            }
            _ => {}
        }
        overlay.poll(target, now);
        if let Some(v) = view.as_mut() {
            v.tick(now);
        }
        if *control_flow != ControlFlow::Exit {
            let icon_wake = view.as_ref().and_then(|v| v.next_frame);
            let wake = match (overlay.next_wake(now), icon_wake) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            *control_flow = wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
        }
    })
}

/// How long a quit from macOS waits for the orchestrator's shutdown (it saves memories and
/// unloads the models) before the process leaves anyway.
const QUIT_BUDGET: Duration = Duration::from_secs(8);

/// Set once the orchestrator has ended; the main thread can wait for it.
#[derive(Default)]
struct Finished {
    done: Mutex<bool>,
    changed: std::sync::Condvar,
}

impl Finished {
    fn set(&self) {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    fn is_set(&self) -> bool {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait up to `budget` for [`Finished::set`]; true when it was set.
    fn wait(&self, budget: Duration) -> bool {
        let guard = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, budget, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }
}

/// End the process without running C++ static destructors (`exit` would, and the speech
/// model's GPU library aborts in one while a model is still loaded).
#[allow(unsafe_code)] // One libc call; the only unsafe in this crate.
fn leave_now() -> ! {
    unsafe extern "C" {
        fn _exit(code: i32) -> !;
    }
    // SAFETY: `_exit` takes no pointers and never returns.
    unsafe { _exit(0) }
}

/// Ask the orchestrator to shut down (it saves memories first and then reports `Quit`), or
/// exit at once if it never started.
fn quit(inputs: &InputSender, ready: bool, view: &mut TrayView, control_flow: &mut ControlFlow) {
    if ready && inputs.send(Input::Shutdown) {
        view.set_notice(Some("Quitting\u{2026}".into()));
    } else {
        *control_flow = ControlFlow::Exit;
    }
}

#[cfg(test)]
mod trust_tests {
    use super::*;

    #[test]
    fn the_menu_switch_follows_the_config_and_writes_it_back() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "# mine\n[agent]\nname = \"Emily\"  # her name\n").expect("write");
        assert!(!TrayModel::new(&Config::load_from(&path).expect("config"), None).trust);
        // Switch on: the new value comes back and the file says so; the comments stay.
        assert!(toggled_trust(&path, false).expect("on"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("# mine") && text.contains("# her name"),
            "{text}"
        );
        let cfg = Config::load_from(&path).expect("config");
        assert!(cfg.agent.trust);
        assert!(TrayModel::new(&cfg, None).trust);
        // And off again.
        assert!(!toggled_trust(&path, true).expect("off"));
        assert!(!Config::load_from(&path).expect("config").agent.trust);
    }

    #[test]
    fn a_broken_config_is_reported_not_overwritten() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[agent\nname = ").expect("write");
        assert!(toggled_trust(&path, false).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "[agent\nname = "
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quit_from_macos_waits_for_the_shutdown_and_no_longer() {
        let f = Arc::new(Finished::default());
        assert!(!f.is_set());
        let t0 = Instant::now();
        assert!(!f.wait(Duration::from_millis(50)), "nothing set it");
        assert!(t0.elapsed() >= Duration::from_millis(50));
        let setter = Arc::clone(&f);
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            setter.set();
        });
        assert!(f.wait(Duration::from_secs(5)));
        assert!(f.is_set());
        h.join().expect("join");
        // Already set: no wait at all.
        assert!(f.wait(Duration::ZERO));
    }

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
