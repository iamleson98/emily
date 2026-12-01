//! The Setup and Settings windows.
//!
//! Two small windows, each a system web view (`wry`) showing one page that is compiled into the
//! program ([`setup.html`](setup.html), [`settings.html`](settings.html)), so a person can set
//! Emily up without a terminal or a text editor. Like the overlay, the windows belong to the
//! tray's event loop and are created and dropped on the main thread.
//!
//! * [`protocol`] is the typed, size-limited language the pages speak (pure, tested).
//! * [`settings`] reads and writes the everyday settings in `config.toml`, keeping the user's
//!   comments and unknown keys (pure, tested).
//! * [`status`] decides what is missing and which step comes next (pure, tested).
//! * [`tasks`] does the work behind the buttons: keys, downloads, microphone, voice.
//!
//! # Safety of the pages
//!
//! * The web view loads only the page it was given: every navigation and every new window is
//!   refused ([`crate::overlay::allows_navigation`]), and the page itself carries a content
//!   policy that forbids loading anything from the network.
//! * A message from the page is believed only when it comes from that page
//!   ([`crate::overlay::is_page_origin`]), and then only after [`protocol::parse_request`]
//!   checked its size and shape; a window may only send the requests that belong to it.
//! * A page never sends addresses or file names; it names a link, and Rust opens a fixed
//!   address.
//! * API keys travel one way only: from the password field to Rust, which checks them, stores
//!   them in the system key store and forgets them. They are not logged, not sent back to the
//!   page, and the page empties the field at once.

pub mod protocol;
pub mod settings;
pub mod status;
pub mod tasks;

use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::Value;
use tao::dpi::LogicalSize;
use tao::event_loop::EventLoopWindowTarget;
use tao::window::{Window, WindowBuilder, WindowId};
use wry::{NewWindowResponse, WebView, WebViewBuilder};

pub use self::protocol::{GuiKind, level_of};
use self::protocol::{event_script, parse_request};
use self::tasks::Backend;
use crate::overlay::{allows_navigation, is_page_origin};

/// The shared look.
const COMMON_CSS: &str = include_str!("common.css");
/// The shared helpers.
const COMMON_JS: &str = include_str!("common.js");
/// The first-run page.
const SETUP_PAGE: &str = include_str!("setup.html");
/// The settings page.
const SETTINGS_PAGE: &str = include_str!("settings.html");

/// What the windows (and their background work) ask the tray's event loop to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuiMsg {
    /// Run this script in the window of this kind.
    Script(GuiKind, String),
    /// Close the window of this kind.
    Close(GuiKind),
    /// The config file or a key changed: reload Emily's settings.
    ConfigSaved,
    /// Open Setup (at a step, or where it left off).
    OpenSetup(Option<String>),
}

/// How the work behind a page talks back to it.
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

    /// Tell the page about something: `window.emily.on(name, payload)`.
    pub fn event(&self, name: &str, payload: Value) {
        (self.send)(GuiMsg::Script(self.kind, event_script(name, &payload)));
    }

    /// Ask the tray to reload the settings.
    pub fn config_changed(&self) {
        (self.send)(GuiMsg::ConfigSaved);
    }
}

/// The page for a window, with the shared style and script put in.
pub fn page(kind: GuiKind) -> String {
    let template = match kind {
        GuiKind::Setup => SETUP_PAGE,
        GuiKind::Settings => SETTINGS_PAGE,
    };
    // `</script>` and friends cannot appear in the shared script, so it can sit in a tag.
    template
        .replacen("/*COMMON_CSS*/", COMMON_CSS, 1)
        .replacen("/*COMMON_JS*/", COMMON_JS, 1)
}

/// What the window is called and how big it starts.
fn window_spec(kind: GuiKind) -> (&'static str, (f64, f64), (f64, f64)) {
    match kind {
        GuiKind::Setup => ("Emily Setup", (760.0, 680.0), (560.0, 520.0)),
        GuiKind::Settings => ("Emily Settings", (760.0, 740.0), (560.0, 520.0)),
    }
}

/// One open window.
struct Panel {
    // The web view goes first so it is dropped before the window it lives in.
    webview: WebView,
    window: Window,
}

/// The two windows, owned by the tray's event loop.
pub struct Gui {
    backend: Arc<Backend>,
    setup: Option<Panel>,
    settings: Option<Panel>,
    /// The macOS menu that makes copy and paste work in the web views (kept alive here).
    #[cfg(target_os = "macos")]
    edit_menu: Option<tray_icon::menu::Menu>,
}

impl Gui {
    /// A Gui whose windows talk to `backend`.
    pub fn new(backend: Arc<Backend>) -> Self {
        Self {
            backend,
            setup: None,
            settings: None,
            #[cfg(target_os = "macos")]
            edit_menu: None,
        }
    }

    /// The backend, for the code that starts the first-run check.
    pub fn backend(&self) -> &Arc<Backend> {
        &self.backend
    }

    fn slot(&mut self, kind: GuiKind) -> &mut Option<Panel> {
        match kind {
            GuiKind::Setup => &mut self.setup,
            GuiKind::Settings => &mut self.settings,
        }
    }

    /// Show the window of `kind`: a new one, or the one that is open (brought to the front).
    pub fn open<T: 'static>(
        &mut self,
        target: &EventLoopWindowTarget<T>,
        kind: GuiKind,
    ) -> Result<()> {
        #[cfg(target_os = "macos")]
        if self.edit_menu.is_none() {
            self.edit_menu = install_edit_menu();
        }
        if let Some(panel) = self.slot(kind) {
            panel.window.set_minimized(false);
            panel.window.set_focus();
            return Ok(());
        }
        let panel = self.create(target, kind)?;
        panel.window.set_focus();
        *self.slot(kind) = Some(panel);
        Ok(())
    }

    /// Run a script in the window of `kind` (ignored when it is closed).
    pub fn eval(&self, kind: GuiKind, script: &str) {
        let panel = match kind {
            GuiKind::Setup => &self.setup,
            GuiKind::Settings => &self.settings,
        };
        if let Some(panel) = panel
            && let Err(e) = panel.webview.evaluate_script(script)
        {
            tracing::debug!("a {kind:?} script failed: {e}");
        }
    }

    /// Close the window of `kind`.
    pub fn close(&mut self, kind: GuiKind) {
        *self.slot(kind) = None;
        self.backend.window_closed();
    }

    /// The user closed a window with its own close button. Returns whether it was ours.
    pub fn window_closed(&mut self, id: WindowId) -> bool {
        for kind in [GuiKind::Setup, GuiKind::Settings] {
            if self
                .slot(kind)
                .as_ref()
                .is_some_and(|p| p.window.id() == id)
            {
                self.close(kind);
                return true;
            }
        }
        false
    }

    fn create<T: 'static>(
        &self,
        target: &EventLoopWindowTarget<T>,
        kind: GuiKind,
    ) -> Result<Panel> {
        let (title, size, min) = window_spec(kind);
        let window = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(size.0, size.1))
            .with_min_inner_size(LogicalSize::new(min.0, min.1))
            .with_resizable(true)
            .with_focused(true)
            .build(target)
            .with_context(|| format!("could not create the {title} window"))?;
        let backend = Arc::clone(&self.backend);
        let webview = WebViewBuilder::new()
            .with_html(page(kind))
            .with_hotkeys_zoom(false)
            // Nothing but the embedded page: no links, no redirects, no new windows, no drops.
            .with_navigation_handler(|url| {
                let allowed = allows_navigation(&url);
                if !allowed {
                    tracing::warn!("blocked a window from navigating to {url}");
                }
                allowed
            })
            .with_new_window_req_handler(|url, _| {
                tracing::warn!("blocked a window from opening {url}");
                NewWindowResponse::Deny
            })
            .with_drag_drop_handler(|_| true)
            .with_ipc_handler(move |request| {
                if !is_page_origin(&request.uri().to_string()) {
                    tracing::warn!("ignored a {kind:?} message from {}", request.uri());
                    return;
                }
                // The message text is never logged: it may hold a key.
                match parse_request(request.body()) {
                    Ok(parsed) if parsed.allowed_in(kind) => backend.handle(kind, parsed),
                    Ok(_) => tracing::warn!("a {kind:?} page sent a request that is not its own"),
                    Err(why) => tracing::warn!("refused a message from the {kind:?} page: {why}"),
                }
            })
            .build(&window)
            .with_context(|| format!("could not create the {title} web view"))?;
        Ok(Panel { webview, window })
    }
}

/// A menu with Edit and Window, so Command-C, V, X, A, Z and W work in the web views. A menu-bar
/// app has no menu of its own, and without one macOS ignores those keys: pasting an API key
/// would not work.
#[cfg(target_os = "macos")]
fn install_edit_menu() -> Option<tray_icon::menu::Menu> {
    use tray_icon::menu::{Menu, PredefinedMenuItem, Submenu};
    let build = || -> Result<Menu> {
        let menu = Menu::new();
        let app = Submenu::with_items("Emily", true, &[&PredefinedMenuItem::hide(None)])?;
        let edit = Submenu::with_items(
            "Edit",
            true,
            &[
                &PredefinedMenuItem::undo(None),
                &PredefinedMenuItem::redo(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::cut(None),
                &PredefinedMenuItem::copy(None),
                &PredefinedMenuItem::paste(None),
                &PredefinedMenuItem::select_all(None),
            ],
        )?;
        let window = Submenu::with_items(
            "Window",
            true,
            &[
                &PredefinedMenuItem::minimize(None),
                &PredefinedMenuItem::close_window(None),
            ],
        )?;
        menu.append_items(&[&app, &edit, &window])?;
        menu.init_for_nsapp();
        Ok(menu)
    };
    match build() {
        Ok(menu) => Some(menu),
        Err(e) => {
            tracing::warn!("could not set up the Edit menu (paste may not work): {e:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn the_pages_are_complete_and_self_contained() {
        for kind in [GuiKind::Setup, GuiKind::Settings] {
            let page = page(kind);
            assert!(
                !page.contains("/*COMMON_"),
                "{kind:?}: shared parts are put in"
            );
            assert!(page.contains("function send("), "{kind:?}");
            assert!(page.contains("--accent"), "{kind:?}");
            // No remote content of any kind: no scripts, styles, images, frames or links by
            // address, and a policy that forbids the network.
            for needle in [
                "src=", "<link", "<iframe", "<img", "<form", "@import", "url(", "<a ",
            ] {
                assert!(!page.contains(needle), "{kind:?} contains {needle}");
            }
            assert!(page.contains("default-src 'none'"), "{kind:?}");
            assert!(
                !page.contains("connect-src"),
                "{kind:?}: the network stays shut"
            );
            assert!(
                !page.contains("innerHTML"),
                "{kind:?}: data is shown as text only"
            );
            assert!(!page.contains("eval("), "{kind:?}");
            assert!(page.contains("window.ipc.postMessage"), "{kind:?}");
            // Light and dark.
            assert!(page.contains("prefers-color-scheme: dark"), "{kind:?}");
            assert!(page.contains("color-scheme"), "{kind:?}");
        }
    }

    #[test]
    fn the_pages_send_only_messages_the_program_understands() {
        // Every `t:` the pages send must parse as a request (checked by its name).
        let known: Vec<&str> = [
            "ready",
            "close",
            "open_link",
            "open_provider_page",
            "save_key",
            "download_models",
            "started",
            "step_done",
            "step_skipped",
            "dismiss",
            "finish",
            "list_mics",
            "mic_start",
            "set_input_device",
            "audio_stop",
            "wake_test",
            "wake_train",
            "enroll_start",
            "enroll_go",
            "voice_forget",
            "microsoft_sign_in",
            "set_login",
            "save_settings",
            "pick_folder",
            "open_config",
            "open_workspace",
            "open_memory",
            "reload_config",
            "open_setup",
        ]
        .into();
        for kind in [GuiKind::Setup, GuiKind::Settings] {
            let page = page(kind);
            let mut rest = page.as_str();
            let mut seen = 0;
            while let Some(at) = rest.find("{ t: \"") {
                rest = &rest[at + 6..];
                let name: String = rest.chars().take_while(|c| *c != '"').collect();
                assert!(
                    known.contains(&name.as_str()),
                    "{kind:?} sends unknown `{name}`"
                );
                seen += 1;
            }
            assert!(seen > 5, "{kind:?} sends {seen} messages");
        }
    }

    #[test]
    fn the_pages_listen_for_events_rust_sends() {
        // Event names the backend emits; each must be handled by at least one page.
        let events = [
            "init",
            "fatal",
            "notice",
            "key_result",
            "model",
            "models_done",
            "mics",
            "level",
            "mic_result",
            "wake_result",
            "train_say",
            "train_recording",
            "train_learning",
            "train_done",
            "enroll_model",
            "enroll_say",
            "enroll_ready",
            "enroll_recording",
            "enroll_captured",
            "enroll_done",
            "voice_forgotten",
            "ms_code",
            "ms_result",
            "login_result",
            "saved",
            "folder",
            "goto",
        ];
        let both = format!("{}{}", page(GuiKind::Setup), page(GuiKind::Settings));
        for name in events {
            assert!(
                both.contains(&format!("listen(\"{name}\""))
                    || both.contains(&format!("\"{name}\"")),
                "no page handles `{name}`"
            );
        }
    }

    #[test]
    fn an_emitter_sends_scripts_for_its_window() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let emit = Emitter::new(
            GuiKind::Setup,
            Arc::new(move |m| sink.lock().expect("lock").push(m)),
        );
        emit.event("level", serde_json::json!({"level": 0.5}));
        emit.config_changed();
        let got = seen.lock().expect("lock").clone();
        assert_eq!(got.len(), 2);
        assert!(matches!(&got[0], GuiMsg::Script(GuiKind::Setup, s) if s.contains("\"level\"")));
        assert_eq!(got[1], GuiMsg::ConfigSaved);
    }
}
