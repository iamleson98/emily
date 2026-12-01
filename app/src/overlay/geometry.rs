//! Where the overlay window goes and where its orb is, in points (logical pixels) with the
//! origin at the top left of the primary display.

/// The display the overlay sits on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// Top-left corner.
    pub origin: (f64, f64),
    /// Width and height.
    pub size: (f64, f64),
}

impl Placement {
    /// A common laptop screen, used when the system will not say.
    pub fn fallback() -> Self {
        Self {
            origin: (0.0, 0.0),
            size: (1440.0, 900.0),
        }
    }
}

/// Gap between the window and the right edge of the display.
pub const RIGHT_MARGIN: f64 = 10.0;
/// Distance from the top of the display: the menu bar (24 pt, 37 pt on a notched MacBook) and a
/// little air.
pub const TOP_INSET: f64 = 40.0;

/// Window size. The card can show up to eight lines of the sentence being spoken plus the
/// transcript and the faded previous sentence, so the window is tall; it stays transparent and
/// click-through everywhere except the orb (see [`over_orb`]), and the view keeps the orb at the
/// same place at the top whatever the card's height.
pub const WINDOW_SIZE: (f64, f64) = (400.0, 320.0);

/// Space left of the orb for its glow.
pub const ORB_LEFT: f64 = 28.0;
/// Space above the orb.
pub const ORB_TOP: f64 = 30.0;
/// The orb's diameter.
pub const ORB_SIZE: f64 = 56.0;

/// The orb's centre inside the window, and how far from it a click still counts. The view lays
/// the orb out from [`ORB_LEFT`], [`ORB_TOP`] and [`ORB_SIZE`]; a test keeps the two in step.
const ORB_CENTRE: (f64, f64) = (56.0, 58.0);
const ORB_RADIUS: f64 = 38.0;

/// The window's top-left corner for a window of `window` size at the top right of `display`.
pub fn top_right(display: &Placement, window: (f64, f64)) -> (f64, f64) {
    (
        display.origin.0 + (display.size.0 - window.0 - RIGHT_MARGIN).max(0.0),
        display.origin.1 + TOP_INSET,
    )
}

/// Is the pointer (global point) over the orb of a window whose top-left corner is `window`?
pub fn over_orb(pointer: (f64, f64), window: (f64, f64)) -> bool {
    let dx = pointer.0 - (window.0 + ORB_CENTRE.0);
    let dy = pointer.1 - (window.1 + ORB_CENTRE.1);
    dx * dx + dy * dy <= ORB_RADIUS * ORB_RADIUS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_sits_at_the_top_right() {
        let display = Placement {
            origin: (0.0, 0.0),
            size: (1512.0, 982.0),
        };
        assert_eq!(top_right(&display, WINDOW_SIZE), (1102.0, 40.0));
    }

    #[test]
    fn a_display_with_an_offset_origin_is_respected() {
        let display = Placement {
            origin: (-1920.0, 0.0),
            size: (1920.0, 1080.0),
        };
        assert_eq!(top_right(&display, WINDOW_SIZE), (-410.0, 40.0));
    }

    #[test]
    fn a_tiny_display_never_pushes_the_window_off_the_left() {
        let display = Placement {
            origin: (0.0, 0.0),
            size: (300.0, 200.0),
        };
        assert_eq!(top_right(&display, WINDOW_SIZE).0, 0.0);
    }

    #[test]
    fn the_orb_stays_inside_the_window_and_the_window_fits_the_display() {
        assert!(ORB_CENTRE.0 + ORB_RADIUS < WINDOW_SIZE.0);
        assert!(ORB_CENTRE.1 + ORB_RADIUS < WINDOW_SIZE.1);
        // A 13" MacBook display is 800+ pt tall.
        assert!(TOP_INSET + WINDOW_SIZE.1 < 700.0);
    }

    #[test]
    fn the_orb_is_laid_out_around_its_centre() {
        assert_eq!(
            (ORB_LEFT + ORB_SIZE / 2.0, ORB_TOP + ORB_SIZE / 2.0),
            ORB_CENTRE
        );
    }

    #[test]
    fn only_the_orb_catches_the_pointer() {
        let window = (1102.0, 40.0);
        let centre = (window.0 + ORB_CENTRE.0, window.1 + ORB_CENTRE.1);
        assert!(over_orb(centre, window));
        assert!(over_orb((centre.0 + 30.0, centre.1 - 20.0), window));
        // The card and the empty corners let clicks through.
        assert!(!over_orb((window.0 + 200.0, window.1 + 58.0), window));
        assert!(!over_orb((window.0 + 3.0, window.1 + 3.0), window));
        assert!(!over_orb((centre.0, centre.1 + ORB_RADIUS + 1.0), window));
        // Anywhere else on the screen too.
        assert!(!over_orb((10.0, 10.0), window));
    }
}
