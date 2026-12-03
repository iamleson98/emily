//! The floating orb and text card shown while Emily is awake.
//!
//! A small borderless, transparent window under the menu bar at the top right of the screen,
//! drawn by gpui. It is made of pure parts, each tested on its own, and a thin shell around them:
//!
//! * [`model`] decides what to show and when (what a conversation looks like, when to fade out).
//! * [`protocol`] is what it decides: the [`Frame`](protocol::Frame) to draw.
//! * [`anim`], [`motion`] and [`orb`] decide what the picture looks like at a given time: fades,
//!   the orb's animations, how far a long sentence has scrolled.
//! * [`card_view`] and [`palette`] decide what the text card contains and in which colours.
//! * [`geometry`] places the window and decides whether the pointer is over the orb.
//! * [`view`] draws a frame and a look; [`native`] does what gpui cannot (click-through).
//! * This module owns the window and the clock.
//!
//! The system calls of [`native`] are queued while the shell's `update` runs and made by
//! [`Overlay::flush`] after it returns (see [`native::Raw`] for why).
//!
//! Costs nothing while idle. No window exists until a conversation first needs one; a hidden
//! window is off screen, so nothing draws it; and the window is destroyed after a minute of
//! being hidden. There is no frame loop: the shell wakes this module at [`Overlay::next_wake`],
//! and that is only a model deadline, a redraw about 30 times a second while the picture is
//! moving, or a look at the pointer 20 times a second while the overlay is on screen.
//!
//! The window ignores the mouse except while the pointer is over the orb, so it never gets in
//! the way of the apps underneath. A window that ignores the mouse receives no events at all, so
//! it cannot tell us when the pointer arrives; the pointer position is polled instead.

pub mod anim;
pub mod card_view;
pub mod geometry;
pub mod labels;
pub mod model;
pub mod motion;
pub mod native;
pub mod orb;
pub mod palette;
pub mod protocol;
pub mod view;

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use gpui_kit::{
    App, AppContext as _, AsyncApp, Bounds, Pixels, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowKind, WindowOptions, point, px, size,
};

use self::anim::{Animation, FRAME_INTERVAL};
use self::geometry::{Placement, WINDOW_SIZE};
use self::model::{Cmd, OverlayModel};
use self::view::OverlayView;
use crate::orchestrator::InputSender;
use crate::ui::UiEvent;

/// How often the pointer is checked while the overlay is on screen.
const POINTER_POLL: Duration = Duration::from_millis(50);

/// The live window.
struct Live {
    handle: WindowHandle<OverlayView>,
    /// The display it was placed on.
    placement: Placement,
    /// Its top-left corner, in points from the top left of the primary display.
    origin: (f64, f64),
    /// The primary display's pixels per point.
    scale: f64,
    /// The window catches the mouse (the pointer is over the orb). Set only once the system
    /// call that switched it succeeded, so a failed call is tried again at the next poll.
    over: bool,
    /// The orb is drawn as hovered.
    hover: bool,
}

/// The overlay: what to show, and (when needed) a window to show it in.
pub struct Overlay {
    model: OverlayModel,
    anim: Animation,
    enabled: bool,
    inputs: InputSender,
    /// What the assistant is called, for the screen-reader labels.
    name: String,
    live: Option<Live>,
    /// The view has not been given the model's latest frame.
    frame_dirty: bool,
    /// When the pointer is looked at next (only while the overlay is on screen).
    next_pointer: Option<Instant>,
    /// When the picture is drawn next (only while it changes).
    next_draw: Option<Instant>,
    /// When it was last drawn.
    last_draw: Option<Instant>,
    /// Creating the window failed; do not try again.
    broken: bool,
    /// A failed mouse-handling switch was logged already (it is retried at every poll).
    passthrough_warned: bool,
    /// System calls for the window, made by [`Overlay::flush`] outside gpui's `update`.
    pending: Vec<NativeOp>,
}

/// A system call for the overlay window, waiting for [`Overlay::flush`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeOp {
    /// Set up a new window (click-through); the overlay gives up if the system refuses.
    Prepare,
    /// Put it on screen without activating it.
    Show,
    /// Let the mouse through and take it off screen.
    Hide,
    /// Let the mouse through (`true`) or catch it.
    Passthrough(bool),
}

impl Overlay {
    /// A hidden overlay. Clicks on the orb go to `inputs`.
    pub fn new(enabled: bool, inputs: InputSender, name: String) -> Self {
        Self {
            name,
            model: OverlayModel::new(),
            anim: Animation::new(Instant::now(), false),
            enabled,
            inputs,
            live: None,
            frame_dirty: false,
            next_pointer: None,
            next_draw: None,
            last_draw: None,
            broken: false,
            passthrough_warned: false,
            pending: Vec::new(),
        }
    }

    /// The assistant's name changed (`agent.name`, after a config reload).
    pub fn set_name(&mut self, name: &str, cx: &mut App) {
        if self.name == name {
            return;
        }
        name.clone_into(&mut self.name);
        if let Some(live) = &self.live {
            let name = name.to_owned();
            let _ = live.handle.update(cx, |view, _, _| view.set_name(name));
        }
    }

    /// Turn the overlay on or off (`assistant.overlay`, after a config reload).
    pub fn set_enabled(&mut self, enabled: bool, cx: &mut App) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if !enabled {
            self.destroy(cx);
            self.model = OverlayModel::new();
        }
    }

    /// Follow what `event` says.
    pub fn handle(&mut self, event: &UiEvent, now: Instant, cx: &mut App) {
        if !self.enabled || self.broken {
            return;
        }
        let cmds = self.model.apply(event, now);
        self.run(cmds, now, cx);
    }

    /// Run due timers: the model's, the pointer check and the next redraw.
    pub fn poll(&mut self, now: Instant, cx: &mut App) {
        if !self.enabled || self.broken {
            return;
        }
        let cmds = self.model.tick(now);
        self.run(cmds, now, cx);
        if self.next_pointer.is_some_and(|at| now >= at) {
            self.follow_pointer(now);
        }
        if self.next_draw.is_some_and(|at| now >= at) {
            self.draw(now, cx);
        }
    }

    /// When [`Overlay::poll`] must run next: a deadline of the model, the next look at the
    /// pointer while the overlay is on screen, the next redraw while the picture moves.
    pub fn next_wake(&self) -> Option<Instant> {
        if !self.enabled || self.broken {
            return None;
        }
        [
            self.model.next_deadline(),
            self.next_pointer,
            self.next_draw,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn run(&mut self, cmds: Vec<Cmd>, now: Instant, cx: &mut App) {
        for cmd in cmds {
            match cmd {
                Cmd::Show => self.show(now, cx),
                Cmd::Push => self.push(now),
                Cmd::Level(level) => {
                    self.anim.set_level(level, now);
                    self.schedule_draw(now);
                }
                Cmd::Pulse => {
                    self.anim.pulse(now);
                    self.schedule_draw(now);
                }
                Cmd::Hide => self.hide(),
                Cmd::Destroy => {
                    tracing::debug!("destroying the overlay window");
                    self.destroy(cx);
                }
            }
        }
    }

    /// Put the window on screen, creating it if there is none.
    fn show(&mut self, now: Instant, cx: &mut App) {
        if !native::SUPPORTED {
            return;
        }
        let placement = primary_placement(cx);
        // A display that came or went while the window was hidden: place it again.
        if self.live.as_ref().is_some_and(|l| l.placement != placement) {
            self.destroy(cx);
        }
        if self.live.is_none() {
            match self.create(placement, now, cx) {
                Ok(live) => {
                    self.live = Some(live);
                    self.pending.push(NativeOp::Prepare);
                }
                Err(e) => {
                    tracing::error!("could not create the overlay: {e:#}");
                    self.broken = true;
                    return;
                }
            }
        }
        self.anim.set_calm(cx.reduce_motion());
        self.push(now);
        // Give the view the first picture before the window is shown, so it never flashes the
        // last one.
        self.draw(now, cx);
        if self.live.is_some() {
            self.pending.push(NativeOp::Show);
        }
        self.next_pointer = Some(now + POINTER_POLL);
    }

    /// The model's frame changed: draw it soon.
    fn push(&mut self, now: Instant) {
        self.anim.apply(self.model.frame(), now);
        self.frame_dirty = true;
        self.schedule_draw(now);
    }

    /// Take the window off screen. A window that is not on screen is not drawn, and nothing
    /// here wakes up for it any more.
    fn hide(&mut self) {
        self.next_pointer = None;
        self.next_draw = None;
        if let Some(live) = &mut self.live {
            live.over = false;
            live.hover = false;
            self.pending.push(NativeOp::Hide);
        }
        // The pointer is no longer over the orb; the next conversation starts from rest.
        self.anim.set_hover(false, Instant::now());
    }

    /// Remove the window and everything that goes with it.
    fn destroy(&mut self, cx: &mut App) {
        // Calls queued for this window would reach a window that is gone.
        self.pending.clear();
        if let Some(live) = self.live.take() {
            let _ = live
                .handle
                .update(cx, |_, window, _| window.remove_window());
        }
        self.anim = Animation::new(Instant::now(), cx.reduce_motion());
        self.frame_dirty = false;
        self.next_pointer = None;
        self.next_draw = None;
        self.last_draw = None;
    }

    /// Ask for a redraw, at most [`FRAME_INTERVAL`] after the last one.
    fn schedule_draw(&mut self, now: Instant) {
        if self.live.is_some() && self.next_draw.is_none() {
            self.next_draw = Some(next_draw_time(now, self.last_draw));
        }
    }

    /// Show the view the picture at `now`, and decide whether another one is due.
    fn draw(&mut self, now: Instant, cx: &mut App) {
        self.next_draw = None;
        let Some(live) = &self.live else { return };
        self.anim.step(now);
        let anim = &self.anim;
        let frame = self.frame_dirty.then(|| self.model.frame().clone());
        let moving = live.handle.update(cx, |view, _, cx| {
            if let Some(frame) = frame {
                view.set_frame(frame);
            }
            let overflows = view.overflows();
            view.set_look(anim.look(now, overflows));
            cx.notify();
            anim.is_moving(now, overflows)
        });
        let Ok(moving) = moving else {
            // The window is gone (closed behind our back): start afresh at the next Show.
            self.live = None;
            return;
        };
        self.frame_dirty = false;
        self.last_draw = Some(now);
        if moving {
            self.next_draw = Some(now + FRAME_INTERVAL);
        }
    }

    /// Let the mouse through everywhere except over the orb.
    fn follow_pointer(&mut self, now: Instant) {
        self.next_pointer = Some(now + POINTER_POLL);
        let Some(live) = &mut self.live else { return };
        let over = native::cursor_global(live.scale)
            .is_some_and(|cursor| geometry::over_orb(cursor, live.origin));
        // `live.over` follows in `flush`, once the call succeeded.
        if over != live.over {
            self.pending.push(NativeOp::Passthrough(!over));
        }
        if over != live.hover {
            live.hover = over;
            self.anim.set_hover(over, now);
            self.schedule_draw(now);
        }
    }

    fn create(&self, placement: Placement, now: Instant, cx: &mut App) -> Result<Live> {
        let origin = geometry::top_right(&placement, WINDOW_SIZE);
        let bounds = Bounds::new(
            point(px(origin.0 as f32), px(origin.1 as f32)),
            size(px(WINDOW_SIZE.0 as f32), px(WINDOW_SIZE.1 as f32)),
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            // A pop-up panel: on every Space, above other windows, without taking the focus. It
            // is put on screen by `native::set_visible` once it has its first picture. Windows
            // places a gpui window only when gpui shows it, so there it starts shown (without
            // the focus) and its first picture follows at once.
            kind: WindowKind::PopUp,
            focus: false,
            show: cfg!(windows),
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            display_id: cx.primary_display().map(|d| d.id()),
            window_background: WindowBackgroundAppearance::Transparent,
            ..WindowOptions::default()
        };
        let frame = self.model.frame().clone();
        let look = Animation::new(now, cx.reduce_motion()).look(now, false);
        let inputs = self.inputs.clone();
        let name = self.name.clone();
        let handle = cx
            .open_window(options, move |window, cx| {
                cx.new(|cx| OverlayView::new(frame, look, inputs, name, window, cx))
            })
            .context("could not create the overlay window")?;
        let scale = handle
            .update(cx, |_, window, _| f64::from(window.scale_factor()))
            .context("could not set up the overlay window")?;
        Ok(Live {
            handle,
            placement,
            origin,
            scale,
            over: false,
            hover: false,
        })
    }
}

impl Overlay {
    /// Make the queued system calls. The owner calls this after every `update` that gave the
    /// overlay something to do, outside any `update` (see [`native::Raw`]).
    pub fn flush(&mut self, cx: &mut AsyncApp) {
        if self.pending.is_empty() {
            return;
        }
        let ops = std::mem::take(&mut self.pending);
        let Some(window) = cx.update(|cx| self.raw_window(cx)) else {
            // A new window that cannot be prepared (no handle to it) may not stay on screen as
            // it is: it could catch the mouse over the apps underneath.
            if ops.iter().any(|op| matches!(op, NativeOp::Prepare)) {
                tracing::error!("the overlay window gave no handle to prepare it");
                cx.update(|cx| {
                    self.broken = true;
                    self.destroy(cx);
                });
            }
            return;
        };
        // Outside the update now; nothing awaits before the handle is dropped.
        let mut refused = false;
        for op in ops {
            match op {
                NativeOp::Prepare => {
                    if !native::prepare(&window) {
                        refused = true;
                        break;
                    }
                }
                NativeOp::Show => {
                    if !native::set_visible(&window, true) {
                        tracing::warn!("could not show the overlay window");
                    }
                }
                NativeOp::Hide => {
                    native::set_passthrough(&window, true);
                    native::set_visible(&window, false);
                    // Hidden: it does not catch the mouse, whatever was switched before.
                    if let Some(live) = &mut self.live {
                        live.over = false;
                    }
                }
                NativeOp::Passthrough(on) => {
                    if native::set_passthrough(&window, on) {
                        if let Some(live) = &mut self.live {
                            live.over = !on;
                        }
                        self.passthrough_warned = false;
                    } else if !self.passthrough_warned {
                        self.passthrough_warned = true;
                        tracing::warn!(
                            "could not change the overlay's mouse handling (trying again while \
                             the pointer moves)"
                        );
                    }
                }
            }
        }
        // `window` is not used past this point; the update below may remove the window.
        if refused {
            // A window the mouse cannot pass through would block the apps underneath.
            tracing::error!("the system did not let the mouse through the overlay window");
            cx.update(|cx| {
                self.broken = true;
                self.destroy(cx);
            });
        }
    }

    /// The overlay window's raw handle, if there is a window. For the smoke test, which reads
    /// the window's styles; use it at once, outside `update` (see [`native::Raw`]).
    pub fn window(&self, cx: &mut AsyncApp) -> Option<native::Raw> {
        cx.update(|cx| self.raw_window(cx))
    }

    /// The raw handle of the live window.
    #[allow(unsafe_code)]
    fn raw_window(&self, cx: &mut App) -> Option<native::Raw> {
        let live = self.live.as_ref()?;
        live.handle
            // SAFETY: the only callers (`flush`, `window`) use the handle right after this
            // update returns, with no `await` in between, so the window is still open.
            .update(cx, |_, window, _| unsafe { native::Raw::of(window) })
            .ok()
            .flatten()
    }

    /// Creating the window failed; the overlay stays off.
    pub fn is_broken(&self) -> bool {
        self.broken
    }
}

/// When to redraw, if something changed at `now` and the last redraw was at `last`.
fn next_draw_time(now: Instant, last: Option<Instant>) -> Instant {
    match last {
        Some(last) => now.max(last + FRAME_INTERVAL),
        None => now,
    }
}

/// A rectangle in points.
fn points(bounds: Bounds<Pixels>) -> Placement {
    Placement {
        origin: (
            f64::from(bounds.origin.x.as_f32()),
            f64::from(bounds.origin.y.as_f32()),
        ),
        size: (
            f64::from(bounds.size.width.as_f32()),
            f64::from(bounds.size.height.as_f32()),
        ),
    }
}

/// The primary display, where the overlay goes.
fn primary_placement(cx: &App) -> Placement {
    cx.primary_display()
        .map_or_else(Placement::fallback, |d| points(d.bounds()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraws_are_at_most_thirty_a_second() {
        let t0 = Instant::now();
        // The first picture is drawn at once.
        assert_eq!(next_draw_time(t0, None), t0);
        // A change right after a draw waits for the frame interval.
        let soon = t0 + Duration::from_millis(5);
        assert_eq!(next_draw_time(soon, Some(t0)), t0 + FRAME_INTERVAL);
        // A change long after a draw is drawn at once.
        let later = t0 + Duration::from_secs(5);
        assert_eq!(next_draw_time(later, Some(t0)), later);
        assert!(FRAME_INTERVAL >= Duration::from_millis(33));
    }

    #[test]
    fn the_pointer_is_checked_about_twenty_times_a_second() {
        assert_eq!(POINTER_POLL, Duration::from_millis(50));
    }

    #[test]
    fn a_display_becomes_a_placement_in_points() {
        let bounds = Bounds::new(point(px(-1920.0), px(0.0)), size(px(1920.0), px(1080.0)));
        assert_eq!(
            points(bounds),
            Placement {
                origin: (-1920.0, 0.0),
                size: (1920.0, 1080.0)
            }
        );
    }
}
