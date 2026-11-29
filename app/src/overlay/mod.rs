//! The floating orb and text card shown while Emily is awake.
//!
//! A small borderless, transparent, always-on-top window under the menu bar at the top right of
//! the screen, drawn by the system web view (`wry`) from a single embedded HTML page. Rust pushes
//! what to show with `evaluate_script`; the page animates it. Everything here runs on the main
//! thread, driven by the tray's event loop: it is fed [`UiEvent`]s and polled for timers.
//!
//! * [`model`] decides what to show and when (pure, tested).
//! * [`protocol`] encodes the messages in both directions (pure, tested).
//! * [`geometry`] places the window and decides whether the pointer is over the orb (pure).
//! * This module owns the window and the web view.
//!
//! The window ignores the mouse except while the pointer is over the orb, so it never gets in
//! the way of the apps underneath. A window that ignores the mouse receives no events at all,
//! so the page cannot tell us when the pointer arrives; the pointer position is polled instead
//! (about 20 times a second, and only while the overlay is on screen).
//!
//! The web view is created when a conversation first needs it and destroyed after a minute of
//! being hidden, so an idle Emily holds no web content process.

pub mod geometry;
pub mod model;
pub mod protocol;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event_loop::EventLoopWindowTarget;
#[cfg(target_os = "macos")]
use tao::platform::macos::WindowBuilderExtMacOS;
use tao::window::{Window, WindowBuilder};
use wry::{NewWindowResponse, WebView, WebViewBuilder};

use self::model::{Cmd, OverlayModel};
use self::protocol::{PageMessage, level_script, parse_page_message, pulse_script, update_script};
use crate::orchestrator::{Input, InputSender};
use crate::ui::UiEvent;

/// Window size in points: [`geometry::WINDOW_SIZE`].
const WINDOW: (f64, f64) = geometry::WINDOW_SIZE;
/// How often the pointer is checked while the overlay is on screen.
const POINTER_POLL: Duration = Duration::from_millis(50);
/// The page, compiled in.
const PAGE: &str = include_str!("overlay.html");
/// The address a page loaded from an HTML string has: the only place the overlay may be, and the
/// only origin its messages are believed from.
const PAGE_URL: &str = "about:blank";

/// May the overlay's web view navigate to `url`? Only to the page it was created with: a link
/// in a reply, a redirect or a script must never turn the always-on-top window into a browser.
pub fn allows_navigation(url: &str) -> bool {
    url == PAGE_URL
}

/// Is `url` the overlay page? Messages posted by anything else (a frame or a page that got in
/// despite the navigation guard) are ignored.
pub fn is_page_origin(url: &str) -> bool {
    url == PAGE_URL
}

/// The live window and its web view.
struct Live {
    window: Window,
    webview: WebView,
    /// The window currently lets the mouse through.
    passthrough: bool,
}

/// The overlay: model plus (when needed) a window.
pub struct Overlay {
    model: OverlayModel,
    enabled: bool,
    live: Option<Live>,
    /// Set by the page when it has loaded; the first frame is drawn then.
    page_ready: Arc<AtomicBool>,
    /// The latest frame has been drawn on the current page.
    drawn_once: bool,
    inputs: InputSender,
    /// Wakes the event loop (a page message arrived).
    wake: Arc<dyn Fn() + Send + Sync>,
    /// Creating the window failed; do not try again.
    broken: bool,
}

impl Overlay {
    /// A hidden overlay. `wake` must make the event loop run once (the page posted a message).
    pub fn new(enabled: bool, inputs: InputSender, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            model: OverlayModel::new(),
            enabled,
            live: None,
            page_ready: Arc::new(AtomicBool::new(false)),
            drawn_once: false,
            inputs,
            wake,
            broken: false,
        }
    }

    /// Turn the overlay on or off (`assistant.overlay`, after a config reload).
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if !enabled {
            self.live = None;
            self.drawn_once = false;
            self.page_ready.store(false, Ordering::SeqCst);
            self.model = OverlayModel::new();
        }
    }

    /// Show what `event` says. Main thread only.
    pub fn handle<T: 'static>(
        &mut self,
        target: &EventLoopWindowTarget<T>,
        event: &UiEvent,
        now: Instant,
    ) {
        if !self.enabled || self.broken {
            return;
        }
        let cmds = self.model.apply(event, now);
        self.run(target, cmds);
    }

    /// Run due timers and follow the pointer. Call on every pass of the event loop.
    pub fn poll<T: 'static>(&mut self, target: &EventLoopWindowTarget<T>, now: Instant) {
        if !self.enabled || self.broken {
            return;
        }
        let cmds = self.model.tick(now);
        self.run(target, cmds);
        if self.page_ready.load(Ordering::SeqCst) && !self.drawn_once && self.live.is_some() {
            self.draw();
        }
        self.follow_pointer();
    }

    /// When the event loop should wake next on the overlay's behalf.
    pub fn next_wake(&self, now: Instant) -> Option<Instant> {
        if !self.enabled || self.broken {
            return None;
        }
        let pointer = (self.live.is_some() && self.model.on_screen()).then(|| now + POINTER_POLL);
        [self.model.next_deadline(), pointer]
            .into_iter()
            .flatten()
            .min()
    }

    fn run<T: 'static>(&mut self, target: &EventLoopWindowTarget<T>, cmds: Vec<Cmd>) {
        for cmd in cmds {
            match cmd {
                Cmd::Show => {
                    if self.live.is_none() {
                        match self.create(target) {
                            Ok(live) => {
                                self.live = Some(live);
                                self.drawn_once = false;
                            }
                            Err(e) => {
                                tracing::error!("could not create the overlay: {e:#}");
                                self.broken = true;
                                return;
                            }
                        }
                    }
                    if let Some(live) = &self.live {
                        live.window.set_visible(true);
                    }
                    self.draw();
                }
                Cmd::Push => self.draw(),
                Cmd::Level(level) => self.eval(&level_script(level)),
                Cmd::Pulse => {
                    // A page that has not loaded yet is about to appear anyway.
                    if self.page_ready.load(Ordering::SeqCst) {
                        self.eval(pulse_script());
                    }
                }
                Cmd::Hide => {
                    if let Some(live) = &mut self.live {
                        live.window.set_visible(false);
                        if !live.passthrough {
                            let _ = live.window.set_ignore_cursor_events(true);
                            live.passthrough = true;
                        }
                    }
                }
                Cmd::Destroy => {
                    tracing::debug!("destroying the overlay web view");
                    self.live = None;
                    self.drawn_once = false;
                    self.page_ready.store(false, Ordering::SeqCst);
                }
            }
        }
    }

    /// Draw the current frame, once the page can take it.
    fn draw(&mut self) {
        if !self.page_ready.load(Ordering::SeqCst) {
            return;
        }
        self.drawn_once = true;
        let script = update_script(self.model.frame());
        self.eval(&script);
    }

    fn eval(&self, script: &str) {
        if let Some(live) = &self.live
            && let Err(e) = live.webview.evaluate_script(script)
        {
            tracing::debug!("overlay script failed: {e}");
        }
    }

    /// Let the mouse through everywhere except over the orb.
    fn follow_pointer(&mut self) {
        let Some(live) = &mut self.live else { return };
        if !self.model.on_screen() {
            return;
        }
        let (Ok(cursor), Ok(origin)) =
            (live.window.cursor_position(), live.window.outer_position())
        else {
            return;
        };
        let primary_scale = live
            .window
            .primary_monitor()
            .map_or(1.0, |m| m.scale_factor());
        let over = geometry::over_orb(
            (cursor.x / primary_scale, cursor.y / primary_scale),
            (
                f64::from(origin.x) / live.window.scale_factor(),
                f64::from(origin.y) / live.window.scale_factor(),
            ),
        );
        let want_passthrough = !over;
        if want_passthrough != live.passthrough
            && live
                .window
                .set_ignore_cursor_events(want_passthrough)
                .is_ok()
        {
            live.passthrough = want_passthrough;
        }
    }

    fn create<T: 'static>(&self, target: &EventLoopWindowTarget<T>) -> Result<Live> {
        let monitor = target.primary_monitor();
        let origin = monitor
            .as_ref()
            .map_or(geometry::Placement::fallback(), |m| {
                let scale = m.scale_factor();
                let (pos, size) = (m.position(), m.size());
                geometry::Placement {
                    origin: (f64::from(pos.x) / scale, f64::from(pos.y) / scale),
                    size: (
                        f64::from(size.width) / scale,
                        f64::from(size.height) / scale,
                    ),
                }
            });
        let (x, y) = geometry::top_right(&origin, WINDOW);
        let window = WindowBuilder::new()
            .with_title("Emily")
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_visible_on_all_workspaces(true)
            .with_focusable(false)
            .with_focused(false)
            .with_visible(false)
            .with_inner_size(LogicalSize::new(WINDOW.0, WINDOW.1))
            .with_position(LogicalPosition::new(x, y));
        // No drop shadow around the transparent window (a macOS-only window option).
        #[cfg(target_os = "macos")]
        let window = window.with_has_shadow(false);
        let window = window
            .build(target)
            .context("could not create the overlay window")?;
        window
            .set_ignore_cursor_events(true)
            .context("could not make the overlay click-through")?;

        self.page_ready.store(false, Ordering::SeqCst);
        let ready = Arc::clone(&self.page_ready);
        let wake = Arc::clone(&self.wake);
        let inputs = self.inputs.clone();
        let webview = WebViewBuilder::new()
            .with_transparent(true)
            .with_accept_first_mouse(true)
            .with_hotkeys_zoom(false)
            .with_html(PAGE)
            .with_navigation_handler(|url| {
                let allowed = allows_navigation(&url);
                if !allowed {
                    tracing::warn!("blocked the overlay from navigating to {url}");
                }
                allowed
            })
            .with_new_window_req_handler(|url, _| {
                tracing::warn!("blocked the overlay from opening a window for {url}");
                NewWindowResponse::Deny
            })
            // Dropping a file on the orb must not make the web view open it.
            .with_drag_drop_handler(|_| true)
            .with_ipc_handler(move |request| {
                if !is_page_origin(&request.uri().to_string()) {
                    tracing::warn!("ignored an overlay message from {}", request.uri());
                    return;
                }
                match parse_page_message(request.body()) {
                    Some(PageMessage::Ready) => {
                        ready.store(true, Ordering::SeqCst);
                        wake();
                    }
                    Some(PageMessage::Stop) => {
                        inputs.send(Input::Cancel);
                    }
                    Some(PageMessage::Start) => {
                        inputs.send(Input::Toggle);
                    }
                    None => tracing::debug!("unknown overlay message"),
                }
            })
            .build(&window)
            .context("could not create the overlay web view")?;
        Ok(Live {
            window,
            webview,
            passthrough: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_overlay_may_only_stay_on_its_own_page() {
        assert!(allows_navigation("about:blank"));
        for url in [
            "https://example.com/",
            "http://localhost:8080/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>x</h1>",
            "about:blank#x",
            "about:srcdoc",
            "",
        ] {
            assert!(!allows_navigation(url), "{url}");
        }
    }

    #[test]
    fn only_the_overlay_page_may_talk_to_the_app() {
        assert!(is_page_origin("about:blank"));
        for url in [
            "https://evil.example/",
            "file:///tmp/x.html",
            "about:srcdoc",
            "",
        ] {
            assert!(!is_page_origin(url), "{url}");
        }
    }
}
