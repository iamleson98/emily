//! The overlay's colours, light and dark.
//!
//! These are the values of the old page's style sheet, one for one. The only change is the
//! card's own opacity: a web view blurs what is behind the card, gpui cannot, so the card is a
//! little more opaque to stay readable over busy windows ([`Palette::card`]).

use gpui_kit::Rgba;

/// A colour from 0 to 255 channels and a 0..1 alpha.
fn rgb(r: u8, g: u8, b: u8, a: f32) -> Rgba {
    Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a,
    }
}

/// An opaque colour from a `0xRRGGBB` number.
fn hex(rgb_value: u32) -> Rgba {
    let [_, r, g, b] = rgb_value.to_be_bytes();
    rgb(r, g, b, 1.0)
}

/// `colour` with its alpha replaced.
pub fn with_alpha(colour: Rgba, a: f32) -> Rgba {
    Rgba { a, ..colour }
}

/// `colour` with its alpha multiplied by `k`.
pub fn faded(colour: Rgba, k: f32) -> Rgba {
    with_alpha(colour, colour.a * k)
}

/// Every colour the overlay draws with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// Main text.
    pub ink: Rgba,
    /// Dim text.
    pub ink_dim: Rgba,
    /// The card's background.
    pub card: Rgba,
    /// The bright line along the card's top edge.
    pub card_edge: Rgba,
    /// The card's border and its dividers.
    pub card_line: Rgba,
    /// Shadows (the card's and the orb's).
    pub shadow: Rgba,
    /// The "?" badge behind a transcript the recogniser was unsure about.
    pub badge: Rgba,
    /// Orb colour A (violet).
    pub a: Rgba,
    /// Orb colour B (cyan).
    pub b: Rgba,
    /// Orb colour C (pink).
    pub c: Rgba,
    /// The orb's glow while a message is shown.
    pub warn: Rgba,
    /// Segment tones of a plugin card.
    pub good: Rgba,
    /// "Almost right".
    pub caution: Rgba,
    /// "Wrong".
    pub bad: Rgba,
    /// "Highlighted".
    pub accent: Rgba,
}

impl Palette {
    /// The palette for a light or dark window.
    pub fn new(dark: bool) -> Self {
        if dark {
            Self {
                ink: rgb(255, 255, 255, 0.94),
                ink_dim: rgb(255, 255, 255, 0.6),
                card: rgb(34, 35, 44, 0.90),
                card_edge: rgb(255, 255, 255, 0.14),
                card_line: rgb(255, 255, 255, 0.1),
                shadow: rgb(0, 0, 0, 0.5),
                badge: rgb(255, 255, 255, 0.16),
                a: hex(0x8478ff),
                b: hex(0x3fd2ff),
                c: hex(0xff74b6),
                warn: hex(0xffb020),
                good: hex(0x5fd68a),
                caution: hex(0xffc247),
                bad: hex(0xff7a85),
                accent: hex(0xa79bff),
            }
        } else {
            Self {
                ink: rgb(20, 22, 30, 0.92),
                ink_dim: rgb(20, 22, 30, 0.58),
                card: rgb(250, 250, 253, 0.92),
                card_edge: rgb(255, 255, 255, 0.85),
                card_line: rgb(20, 22, 30, 0.08),
                shadow: rgb(30, 30, 60, 0.22),
                badge: rgb(20, 22, 30, 0.12),
                a: hex(0x6a5cff),
                b: hex(0x29c7ff),
                c: hex(0xff5fa8),
                warn: hex(0xffb020),
                good: hex(0x14803f),
                caution: hex(0x9a6200),
                bad: hex(0xc8283c),
                accent: hex(0x5444e0),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn the_light_palette_is_the_pages() {
        let p = Palette::new(false);
        assert!(close(p.ink.r, 20.0 / 255.0) && close(p.ink.a, 0.92));
        assert!(close(p.ink_dim.a, 0.58));
        // The orb's violet is #6a5cff.
        assert!(close(p.a.r, 0x6a as f32 / 255.0) && close(p.a.b, 1.0) && close(p.a.a, 1.0));
        assert!(close(p.good.g, 0x80 as f32 / 255.0));
    }

    #[test]
    fn the_dark_palette_has_light_ink_and_a_dark_card() {
        let (light, dark) = (Palette::new(false), Palette::new(true));
        assert!(dark.ink.r > 0.9 && light.ink.r < 0.2);
        assert!(dark.card.r < 0.2 && light.card.r > 0.9);
        assert_ne!(dark.good, light.good);
        // The warning colour is the same in both.
        assert_eq!(dark.warn, light.warn);
    }

    #[test]
    fn the_card_stays_translucent_but_readable() {
        for dark in [false, true] {
            let card = Palette::new(dark).card;
            assert!((0.8..1.0).contains(&card.a), "{}", card.a);
        }
    }

    #[test]
    fn alpha_helpers() {
        let c = rgb(10, 20, 30, 0.5);
        assert!(close(with_alpha(c, 0.25).a, 0.25));
        assert!(close(faded(c, 0.5).a, 0.25));
        assert!(close(faded(c, 0.5).g, c.g));
    }
}
