//! The Setup and Settings windows.
//!
//! * [`protocol`] is the typed, size-limited language the windows speak (pure, tested).
//! * [`settings`] reads and writes the everyday settings in `config.toml`, keeping the user's
//!   comments and unknown keys (pure, tested).
//! * [`status`] decides what is missing and which step comes next (pure, tested).
//! * [`tasks`] does the work behind the buttons: keys, downloads, microphone, voice.
//!
//! The windows themselves are being moved from a web view to gpui; until they are back, `Gui`
//! cannot open them.

// Nothing calls the backend until the gpui windows are back (they are its only users), so for
// now most of it is unused. The marks come off with the windows.
#[allow(dead_code)]
pub mod events;
#[cfg(feature = "preview")]
pub mod preview;
#[allow(dead_code)]
pub mod protocol;
#[allow(dead_code)]
pub mod settings;
pub mod settings_model;
mod settings_pages;
mod settings_rows;
mod settings_view;
#[allow(dead_code)]
pub mod status;
#[allow(dead_code)]
pub mod tasks;

use std::rc::Rc;
use std::sync::Arc;

pub use self::events::GuiEvent;
pub use self::protocol::{GuiKind, level_of};
use self::settings_view::SettingsWindow;
use self::tasks::Backend;
use anyhow::{Result, bail};
use gpui_kit::App;

/// What the windows (and their background work) ask the shell to do.
#[allow(dead_code)]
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
#[allow(dead_code)]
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
        self.handle(kind, request);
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
}

impl Gui {
    /// A Gui whose windows talk to `backend`.
    pub fn new(backend: Arc<Backend>) -> Self {
        Self {
            backend,
            settings: None,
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
            GuiKind::Setup => bail!("the Setup window is not available yet"),
        }
    }

    /// Hand an event from the background work to the window of `kind` (ignored when closed).
    pub fn deliver(&mut self, kind: GuiKind, event: GuiEvent, cx: &mut App) {
        if kind == GuiKind::Settings
            && let Some(window) = self.settings.as_ref().filter(|w| w.is_open(cx))
        {
            window.deliver(event, cx);
        }
    }

    /// Close the window of `kind`.
    pub fn close(&mut self, kind: GuiKind, cx: &mut App) {
        if kind == GuiKind::Settings {
            self.settings = None;
        }
        let _ = cx;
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
