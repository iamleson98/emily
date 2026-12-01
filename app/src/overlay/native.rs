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
//! Only macOS is done. Elsewhere [`SUPPORTED`] is false and the overlay shows nothing (the tray
//! icon and the hotkey start and cancel a conversation just as well); see the Windows TODO on
//! the fallback module below.

#![allow(unsafe_code)]

use raw_window_handle::HasWindowHandle;

/// Can the overlay window be made click-through here? If not, the overlay must not open one:
/// a transparent window that catches every click would block what is underneath.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

/// Set up a freshly created overlay window: no drop shadow of its own (the card draws its own),
/// and the mouse falls through it.
pub fn prepare(window: &impl HasWindowHandle) {
    imp::prepare(window);
    set_passthrough(window, true);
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

    pub fn prepare(window: &impl HasWindowHandle) {
        if let Some(window) = ns_window(window) {
            window.setHasShadow(false);
        }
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

/// Everywhere but macOS: nothing is done, and [`SUPPORTED`] is false, so the overlay does not
/// open a window it could not make click-through.
///
/// TODO(windows): click-through with `WS_EX_LAYERED | WS_EX_TRANSPARENT` on the `HWND`
/// (`RawWindowHandle::Win32`, `SetWindowLongPtrW`, plus `SetLayeredWindowAttributes` once; check
/// it works with gpui's swapchain); show and hide with `ShowWindow(SW_SHOWNOACTIVATE / SW_HIDE)`;
/// the pointer from `GetCursorPos` divided by the display's scale (the `scale` argument of
/// [`cursor_global`]); and check topmost, no-activate and transparency of gpui's `PopUp` window.
#[cfg(not(target_os = "macos"))]
mod imp {
    use raw_window_handle::HasWindowHandle;

    pub fn prepare(_window: &impl HasWindowHandle) {}

    pub fn set_passthrough(_window: &impl HasWindowHandle, _on: bool) -> bool {
        false
    }

    pub fn set_visible(_window: &impl HasWindowHandle, _visible: bool) -> bool {
        false
    }

    pub fn cursor_global(_scale: f64) -> Option<(f64, f64)> {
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
}
