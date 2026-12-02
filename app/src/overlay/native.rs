//! The few things gpui cannot do for the overlay window, done with the system's own calls:
//!
//! * let the mouse fall through the window ([`set_passthrough`]), so the transparent overlay
//!   never gets in the way of the apps underneath;
//! * take the window off screen without destroying it, and put it back ([`set_visible`]): a
//!   window that is not on screen is not drawn by anyone, which is what makes a hidden overlay
//!   free;
//! * read where the pointer is ([`cursor_global`]), which a window that ignores the mouse cannot
//!   be told.
//!
//! All of it works on the window's raw handle. The unsafe code is confined to this module and
//! is described where it is used.
//!
//! macOS uses AppKit; Windows sets extended window styles on the `HWND` (see the Windows module
//! below). Elsewhere [`SUPPORTED`] is false and the overlay shows nothing (the tray icon and the
//! hotkey start and cancel a conversation just as well).

#![allow(unsafe_code)]

use raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle, WindowHandle};

/// A window's raw handle, for making the system calls below outside gpui's `update`.
///
/// They must not run inside it: `AsyncApp::update` keeps the app borrowed for its whole
/// closure, and Windows answers these calls at once with messages for the window (showing it
/// asks gpui to draw, a hit test asks where the mouse is), which gpui then cannot handle: it
/// logs "already borrowed" and skips them. So the overlay reads the handle inside a short
/// `update` and makes the calls after that returns, on the same thread.
///
/// The handle does not keep the window alive, so it can only be made with [`Raw::of`], whose
/// caller promises to use it at once.
pub struct Raw(RawWindowHandle);

impl Raw {
    /// The raw handle of `window`.
    ///
    /// # Safety
    /// The window must still be open whenever the handle is used: use it right away, before
    /// the event loop runs again (no `await` in between), and never keep it.
    #[must_use]
    pub unsafe fn of(window: &impl HasWindowHandle) -> Option<Self> {
        Some(Self(window.window_handle().ok()?.as_raw()))
    }
}

impl HasWindowHandle for Raw {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        // SAFETY: `Raw::of`'s caller promised the window is still open while this is used.
        Ok(unsafe { WindowHandle::borrow_raw(self.0) })
    }
}

/// Can the overlay window be made click-through here? If not, the overlay must not open one:
/// a transparent window that catches every click would block what is underneath.
pub const SUPPORTED: bool = cfg!(any(target_os = "macos", windows));

/// Set up a freshly created overlay window: no drop shadow of its own (the card draws its own),
/// and the mouse falls through it. Returns whether the system accepted the click-through: when
/// it did not, the overlay must not be shown (it would block the apps underneath).
pub fn prepare(window: &impl HasWindowHandle) -> bool {
    imp::prepare(window) && set_passthrough(window, true)
}

/// Make the window ignore the mouse (`true`, clicks go to what is underneath) or catch it.
/// Returns whether the system accepted the change.
pub fn set_passthrough(window: &impl HasWindowHandle, on: bool) -> bool {
    imp::set_passthrough(window, on)
}

/// Put the window on screen, in front of the others and without making Emily the active app
/// (`true`), or take it off screen (`false`). Returns whether the system accepted it.
pub fn set_visible(window: &impl HasWindowHandle, visible: bool) -> bool {
    imp::set_visible(window, visible)
}

/// Where the pointer is, in points from the top left of the primary display (the same space as
/// [`geometry`](super::geometry)). `scale` is the primary display's pixels per point; it is
/// only needed where the system reports pixels (Windows).
pub fn cursor_global(scale: f64) -> Option<(f64, f64)> {
    imp::cursor_global(scale)
}

/// What the system says about the overlay window, for the smoke test (`emily run --smoke`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowFacts {
    /// The extended window style bits (Windows `GWL_EXSTYLE`); `None` where there is none.
    pub ex_style: Option<u32>,
    /// The window is on screen.
    pub visible: bool,
    /// The window is the one that has the keyboard (it must never be).
    pub foreground: bool,
    /// The system's hit test at the window's centre finds the window itself (with the mouse
    /// passing through it, it should find what is underneath).
    pub hit_at_centre: bool,
}

/// Read back what the system thinks of the window. `None` where this is not done.
pub fn window_facts(window: &impl HasWindowHandle) -> Option<WindowFacts> {
    imp::window_facts(window)
}

/// Windows extended window styles, spelled out so the style arithmetic is tested on every
/// system. A Windows test checks them against the system headers.
#[cfg_attr(not(windows), allow(dead_code))]
mod ex_style {
    /// Always above the windows that are not topmost.
    pub const TOPMOST: u32 = 0x0000_0008;
    /// The mouse goes through to the windows underneath (with [`LAYERED`]).
    pub const TRANSPARENT: u32 = 0x0000_0020;
    /// No taskbar button, not in Alt+Tab.
    pub const TOOLWINDOW: u32 = 0x0000_0080;
    /// A layered window: needed for [`TRANSPARENT`] to reach windows of other programs.
    pub const LAYERED: u32 = 0x0008_0000;
    /// Clicking it does not make it the active window.
    pub const NOACTIVATE: u32 = 0x0800_0000;
}

/// The extended style of the overlay window, from the style it has (`old`): always layered and
/// never activated, and the mouse goes through it when `passthrough` is on. Other bits are kept.
#[cfg_attr(not(windows), allow(dead_code))]
fn overlay_ex_style(old: u32, passthrough: bool) -> u32 {
    let style = old | ex_style::LAYERED | ex_style::NOACTIVATE;
    if passthrough {
        style | ex_style::TRANSPARENT
    } else {
        style & !ex_style::TRANSPARENT
    }
}

/// Whether `style` is what the overlay needs: topmost, no taskbar button, layered, never
/// activated, and click-through as asked.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn overlay_style_ok(style: u32, passthrough: bool) -> bool {
    let needed =
        ex_style::TOPMOST | ex_style::TOOLWINDOW | ex_style::LAYERED | ex_style::NOACTIVATE;
    style & needed == needed && (style & ex_style::TRANSPARENT != 0) == passthrough
}

/// A position in pixels as points, for a display with `scale` pixels per point (a zero or odd
/// scale counts as 1).
#[cfg_attr(not(windows), allow(dead_code))]
fn pixels_to_points(x: i32, y: i32, scale: f64) -> (f64, f64) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (f64::from(x) / scale, f64::from(y) / scale)
}

/// macOS measures up from the bottom of the primary display; the overlay measures down from the
/// top.
#[cfg(any(target_os = "macos", test))]
fn flip_y(primary_height: f64, y_from_bottom: f64) -> f64 {
    primary_height - y_from_bottom
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSEvent, NSScreen, NSView, NSWindow};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    /// The `NSWindow` behind a gpui window.
    fn ns_window(handle: &impl HasWindowHandle) -> Option<Retained<NSWindow>> {
        let RawWindowHandle::AppKit(raw) = handle.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: gpui hands out the pointer of its own `NSView`, which stays alive as long as
        // the window does, and the borrowed handle we got it from is still alive here. Every
        // caller is on the main thread, as AppKit needs.
        let view: &NSView = unsafe { raw.ns_view.cast::<NSView>().as_ref() };
        view.window()
    }

    pub fn prepare(window: &impl HasWindowHandle) -> bool {
        ns_window(window).is_some_and(|window| {
            window.setHasShadow(false);
            true
        })
    }

    pub fn window_facts(_window: &impl HasWindowHandle) -> Option<super::WindowFacts> {
        None
    }

    pub fn set_passthrough(window: &impl HasWindowHandle, on: bool) -> bool {
        ns_window(window).is_some_and(|w| {
            w.setIgnoresMouseEvents(on);
            true
        })
    }

    pub fn set_visible(window: &impl HasWindowHandle, visible: bool) -> bool {
        ns_window(window).is_some_and(|w| {
            if visible {
                // Unlike `makeKeyAndOrderFront`, this does not activate the app.
                w.orderFrontRegardless();
            } else {
                w.orderOut(None);
            }
            true
        })
    }

    pub fn cursor_global(_scale: f64) -> Option<(f64, f64)> {
        let mtm = MainThreadMarker::new()?;
        // The first screen is the primary one, the one with the menu bar.
        let height = NSScreen::screens(mtm).firstObject()?.frame().size.height;
        let at = NSEvent::mouseLocation();
        Some((at.x, super::flip_y(height, at.y)))
    }
}

/// Windows: gpui's `PopUp` window is already topmost, without a taskbar button, and drawn by
/// DirectComposition (`WS_EX_NOREDIRECTIONBITMAP`). This adds `WS_EX_LAYERED` (which a
/// click-through window needs for the mouse to reach other programs), `WS_EX_NOACTIVATE`, and
/// `WS_EX_TRANSPARENT` while the mouse should pass through. The window is created shown (gpui
/// places a window only when it shows it) and shown and hidden here without activating it.
///
/// Not proven by CI, only on a real PC: that a layered window still draws gpui's
/// DirectComposition picture with its transparency. If it does not, `assistant.overlay = false`
/// turns the overlay off; the window is already only as big as the orb and its card.
#[cfg(windows)]
mod imp {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
        HWND_TOPMOST, IsWindowVisible, LWA_ALPHA, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, WindowFromPoint,
    };

    /// The `HWND` behind a gpui window.
    fn hwnd(handle: &impl HasWindowHandle) -> Option<HWND> {
        let RawWindowHandle::Win32(raw) = handle.window_handle().ok()?.as_raw() else {
            return None;
        };
        Some(raw.hwnd.get() as HWND)
    }

    fn ex_style(hwnd: HWND) -> u32 {
        // SAFETY: `hwnd` is gpui's live window (the borrowed handle we got it from is alive);
        // reading a window long has no other precondition. The style bits fit in 32 bits.
        unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 }
    }

    /// Set the overlay's extended style and read it back; true when the system kept it.
    fn set_ex_style(hwnd: HWND, passthrough: bool) -> bool {
        let wanted = super::overlay_ex_style(ex_style(hwnd), passthrough);
        // SAFETY: as in `ex_style`; the new value is a plain set of style bits.
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted as isize) };
        ex_style(hwnd) == wanted
    }

    pub fn prepare(window: &impl HasWindowHandle) -> bool {
        let Some(hwnd) = hwnd(window) else {
            return false;
        };
        if !set_ex_style(hwnd, true) {
            return false;
        }
        // A layered window shows nothing until it has its attributes: fully opaque (the
        // picture's own transparency still applies).
        // SAFETY: `hwnd` is gpui's live window; the call takes no pointers.
        unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) != 0 }
    }

    pub fn set_passthrough(window: &impl HasWindowHandle, on: bool) -> bool {
        hwnd(window).is_some_and(|hwnd| set_ex_style(hwnd, on))
    }

    pub fn set_visible(window: &impl HasWindowHandle, visible: bool) -> bool {
        let Some(hwnd) = hwnd(window) else {
            return false;
        };
        // SAFETY: `hwnd` is gpui's live window; these calls take no pointers. `ShowWindow`
        // returns the previous visibility, not success, so it is not checked.
        unsafe {
            if visible {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                // In front of other topmost windows too, still without taking the focus.
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                ) != 0
            } else {
                ShowWindow(hwnd, SW_HIDE);
                true
            }
        }
    }

    pub fn cursor_global(scale: f64) -> Option<(f64, f64)> {
        let mut at = POINT { x: 0, y: 0 };
        // SAFETY: `at` is a valid, writable POINT.
        if unsafe { GetCursorPos(&mut at) } == 0 {
            return None;
        }
        // Emily is DPI aware, so the system reports pixels; the overlay works in points.
        Some(super::pixels_to_points(at.x, at.y, scale))
    }

    pub fn window_facts(window: &impl HasWindowHandle) -> Option<super::WindowFacts> {
        let hwnd = hwnd(window)?;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `hwnd` is gpui's live window and `rect` a valid, writable RECT; the other
        // calls take no pointers.
        unsafe {
            let hit_at_centre = GetWindowRect(hwnd, &mut rect) != 0 && {
                let centre = POINT {
                    x: rect.left + (rect.right - rect.left) / 2,
                    y: rect.top + (rect.bottom - rect.top) / 2,
                };
                WindowFromPoint(centre) == hwnd
            };
            Some(super::WindowFacts {
                ex_style: Some(ex_style(hwnd)),
                visible: IsWindowVisible(hwnd) != 0,
                foreground: GetForegroundWindow() == hwnd,
                hit_at_centre,
            })
        }
    }
}

/// Everywhere else: nothing is done, and [`SUPPORTED`] is false, so the overlay does not open a
/// window it could not make click-through.
#[cfg(not(any(target_os = "macos", windows)))]
mod imp {
    use raw_window_handle::HasWindowHandle;

    pub fn prepare(_window: &impl HasWindowHandle) -> bool {
        false
    }

    pub fn set_passthrough(_window: &impl HasWindowHandle, _on: bool) -> bool {
        false
    }

    pub fn set_visible(_window: &impl HasWindowHandle, _visible: bool) -> bool {
        false
    }

    pub fn cursor_global(_scale: f64) -> Option<(f64, f64)> {
        None
    }

    pub fn window_facts(_window: &impl HasWindowHandle) -> Option<super::WindowFacts> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_height_is_measured_from_the_top() {
        // The top edge of a 982 pt display is 982 from the bottom.
        assert_eq!(flip_y(982.0, 982.0), 0.0);
        assert_eq!(flip_y(982.0, 0.0), 982.0);
        assert_eq!(flip_y(982.0, 942.0), 40.0);
        // A second display above the primary one has negative heights from the top.
        assert!(flip_y(982.0, 1500.0) < 0.0);
    }

    #[test]
    fn the_overlay_style_is_layered_never_active_and_click_through_on_demand() {
        // gpui's pop-up: topmost, no taskbar button, plus WS_EX_NOREDIRECTIONBITMAP (0x200000).
        let gpui = ex_style::TOPMOST | ex_style::TOOLWINDOW | 0x0020_0000;
        let through = overlay_ex_style(gpui, true);
        assert!(overlay_style_ok(through, true));
        assert_eq!(through & 0x0020_0000, 0x0020_0000, "other bits are kept");
        let catching = overlay_ex_style(through, false);
        assert!(overlay_style_ok(catching, false));
        assert!(!overlay_style_ok(catching, true));
        assert_eq!(catching & ex_style::TRANSPARENT, 0);
        // Back again: the same style as the first time.
        assert_eq!(overlay_ex_style(catching, true), through);
        // gpui's style alone is not enough.
        assert!(!overlay_style_ok(gpui, true));
        assert!(!overlay_style_ok(gpui, false));
    }

    #[test]
    fn pixels_become_points() {
        assert_eq!(pixels_to_points(300, 150, 1.5), (200.0, 100.0));
        assert_eq!(pixels_to_points(-200, 10, 2.0), (-100.0, 5.0));
        assert_eq!(pixels_to_points(7, 9, 0.0), (7.0, 9.0));
        assert_eq!(pixels_to_points(7, 9, f64::NAN), (7.0, 9.0));
    }

    /// The spelled-out style bits are the system's.
    #[cfg(windows)]
    #[test]
    fn the_style_bits_match_the_system_headers() {
        use windows_sys::Win32::UI::WindowsAndMessaging as w;
        assert_eq!(ex_style::TOPMOST, w::WS_EX_TOPMOST);
        assert_eq!(ex_style::TRANSPARENT, w::WS_EX_TRANSPARENT);
        assert_eq!(ex_style::TOOLWINDOW, w::WS_EX_TOOLWINDOW);
        assert_eq!(ex_style::LAYERED, w::WS_EX_LAYERED);
        assert_eq!(ex_style::NOACTIVATE, w::WS_EX_NOACTIVATE);
    }
}
