//! The floating orb and text card shown while Emily is awake.
//!
//! * [`model`] decides what to show and when (pure, tested).
//! * [`protocol`] describes what is drawn (pure, tested).
//! * [`geometry`] places the window and decides whether the pointer is over the orb (pure).
//!
//! The window is being moved from a web view to gpui. Until it is back, [`Overlay`] follows the
//! events but draws nothing.

// The drawing half of these modules has no user until the gpui window lands.
#[allow(dead_code)]
pub mod geometry;
#[allow(dead_code)]
pub mod model;
#[allow(dead_code)]
pub mod protocol;

use std::time::Instant;

use gpui_kit::App;

use self::model::OverlayModel;
use crate::ui::UiEvent;

/// The overlay: what to show, without a window.
pub struct Overlay {
    model: OverlayModel,
    enabled: bool,
}

impl Overlay {
    /// A hidden overlay.
    pub fn new(enabled: bool) -> Self {
        Self {
            model: OverlayModel::new(),
            enabled,
        }
    }

    /// Turn the overlay on or off (`assistant.overlay`, after a config reload).
    pub fn set_enabled(&mut self, enabled: bool, _cx: &mut App) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if !enabled {
            self.model = OverlayModel::new();
        }
    }

    /// Follow what `event` says.
    pub fn handle(&mut self, event: &UiEvent, now: Instant, _cx: &mut App) {
        if self.enabled {
            self.model.apply(event, now);
        }
    }

    /// Run due timers.
    pub fn poll(&mut self, now: Instant, _cx: &mut App) {
        if self.enabled {
            self.model.tick(now);
        }
    }

    /// When [`Overlay::poll`] must run next.
    pub fn next_wake(&self) -> Option<Instant> {
        if self.enabled {
            self.model.next_deadline()
        } else {
            None
        }
    }
}
