//! The Setup and Settings windows.
//!
//! * [`protocol`] is the typed, size-limited language the windows speak (pure, tested).
//! * [`settings`] reads and writes the everyday settings in `config.toml`, keeping the user's
//!   comments and unknown keys (pure, tested).
//! * [`status`] decides what is missing and which step comes next (pure, tested).
//! * [`tasks`] does the work behind the buttons: keys, downloads, microphone, voice.
//!
//! * [`settings_model`] / [`setup_model`] hold what each window knows and decides (pure,
//!   tested); `settings_view` / `setup_view` draw them with gpui.

pub mod events;
mod look;
#[cfg(feature = "preview")]
pub mod preview;
pub mod protocol;
pub mod settings;
mod settings_choices;
pub mod settings_model;
mod settings_pages;
mod settings_rows;
mod settings_view;
pub mod setup_model;
mod setup_view;
pub mod status;
pub mod tasks;

use std::rc::Rc;
use std::sync::Arc;

pub use self::events::GuiEvent;
pub use self::protocol::{GuiKind, level_of};
use self::settings_view::SettingsWindow;
use self::setup_view::SetupWindow;
use self::tasks::Backend;
use anyhow::Result;
use gpui_kit::App;

/// What the windows (and their background work) ask the shell to do.
#[derive(Debug, Clone, PartialEq)]
pub enum GuiMsg {
    /// Tell the window of this kind about something.
    Event(GuiKind, GuiEvent),
    /// Close the window of this kind.
    Close(GuiKind),
    /// The config file or a key changed: reload Emily's settings.
    ConfigSaved,
    /// Open Setup (at a step, or where it left off).
    OpenSetup(Option<String>),
    /// Start spoken wake-word training.
    TrainWake,
}

/// How the work behind a window talks back to it.
#[derive(Clone)]
pub struct Emitter {
    kind: GuiKind,
    send: Arc<dyn Fn(GuiMsg) + Send + Sync>,
}

impl Emitter {
    /// An emitter for the window of `kind`.
    pub fn new(kind: GuiKind, send: Arc<dyn Fn(GuiMsg) + Send + Sync>) -> Self {
        Self { kind, send }
    }

    /// The window this talks to.
    pub fn kind(&self) -> GuiKind {
        self.kind
    }

    /// Tell the window about something.
    pub fn send(&self, event: GuiEvent) {
        (self.send)(GuiMsg::Event(self.kind, event));
    }

    /// Ask the shell to reload the settings.
    pub fn config_changed(&self) {
        (self.send)(GuiMsg::ConfigSaved);
    }
}

/// What a window needs from the program: to ask for work, and to say it has closed. The
/// [`Backend`] is the real one; a preview can stand in with one that does nothing.
pub trait Requester {
    /// Ask for something (answers come back as [`GuiEvent`]s).
    fn request(&self, kind: GuiKind, request: protocol::Request);
    /// The window was closed: stop what it started.
    fn window_closed(&self);
}

impl Requester for Arc<Backend> {
    fn request(&self, kind: GuiKind, request: protocol::Request) {
        // Each window may only send its own requests (a bug in one must not move the other's
        // progress or save settings from the wrong place).
        if request.allowed_in(kind) {
            self.handle(kind, request);
        } else {
            tracing::warn!("the {kind:?} window may not send {request:?}");
        }
    }

    fn window_closed(&self) {
        Backend::window_closed(self);
    }
}

/// The windows' owner. Created by the shell; windows are opened, fed and closed on the main
/// thread. A window exists only while it is open.
pub struct Gui {
    backend: Arc<Backend>,
    settings: Option<SettingsWindow>,
    setup: Option<SetupWindow>,
}

impl Gui {
    /// A Gui whose windows talk to `backend`.
    pub fn new(backend: Arc<Backend>) -> Self {
        Self {
            backend,
            settings: None,
            setup: None,
        }
    }

    /// The backend, for the code that starts the first-run check.
    pub fn backend(&self) -> &Arc<Backend> {
        &self.backend
    }

    /// Show the window of `kind`: a new one, or the one that is open (brought to the front).
    pub fn open(&mut self, kind: GuiKind, cx: &mut App) -> Result<()> {
        match kind {
            GuiKind::Settings => {
                if let Some(window) = self.settings.as_ref().filter(|w| w.is_open(cx)) {
                    window.activate(cx);
                } else {
                    self.settings = Some(SettingsWindow::open(
                        cx,
                        Rc::new(Arc::clone(&self.backend)),
                    )?);
                }
                Ok(())
            }
            GuiKind::Setup => {
                // A new window starts where the backend says (`set_start_at`, read when it
                // answers `Request::Ready`).
                if let Some(window) = self.setup.as_ref().filter(|w| w.is_open(cx)) {
                    window.activate(cx);
                    // Asked to start at a step (from Settings): go there now.
                    if let Some(step) = self.backend.take_start_at() {
                        window.deliver(GuiEvent::Goto(step), cx);
                    }
                } else {
                    self.setup = Some(SetupWindow::open(cx, Rc::new(Arc::clone(&self.backend)))?);
                }
                Ok(())
            }
        }
    }

    /// The window of `kind` is open.
    pub fn is_open(&self, kind: GuiKind, cx: &mut App) -> bool {
        match kind {
            GuiKind::Settings => self.settings.as_ref().is_some_and(|w| w.is_open(cx)),
            GuiKind::Setup => self.setup.as_ref().is_some_and(|w| w.is_open(cx)),
        }
    }

    /// Close the window of `kind` from the program's side (the smoke test does).
    pub fn close_window(&mut self, kind: GuiKind, cx: &mut App) {
        match kind {
            GuiKind::Settings => {
                if let Some(window) = self.settings.take() {
                    window.close(cx);
                }
            }
            GuiKind::Setup => {
                if let Some(window) = self.setup.take() {
                    window.close(cx);
                }
            }
        }
        self.backend.window_closed();
    }

    /// Hand an event from the background work to the window of `kind` (ignored when closed).
    pub fn deliver(&mut self, kind: GuiKind, event: GuiEvent, cx: &mut App) {
        match kind {
            GuiKind::Settings => {
                if let Some(window) = self.settings.as_ref().filter(|w| w.is_open(cx)) {
                    window.deliver(event, cx);
                }
            }
            GuiKind::Setup => {
                if let Some(window) = self.setup.as_ref().filter(|w| w.is_open(cx)) {
                    window.deliver(event, cx);
                }
            }
        }
    }

    /// Close the window of `kind`.
    pub fn close(&mut self, kind: GuiKind, cx: &mut App) {
        match kind {
            GuiKind::Settings => self.settings = None,
            GuiKind::Setup => {
                if let Some(window) = self.setup.take() {
                    window.close(cx);
                }
            }
        }
        self.backend.window_closed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn an_emitter_sends_events_for_its_window() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let emit = Emitter::new(
            GuiKind::Setup,
            Arc::new(move |m| sink.lock().expect("lock").push(m)),
        );
        emit.send(GuiEvent::Level(0.5));
        emit.config_changed();
        let got = seen.lock().expect("lock").clone();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], GuiMsg::Event(GuiKind::Setup, GuiEvent::Level(0.5)));
        assert_eq!(got[1], GuiMsg::ConfigSaved);
    }
}
