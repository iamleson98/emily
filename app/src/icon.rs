//! Menu-bar icons drawn in code: anti-aliased RGBA buffers, no asset files.
//!
//! The icon is a small version of the overlay's orb: a glossy violet, cyan and pink sphere with
//! a fixed highlight at the top left. Each state moves in its own way, and also has its own
//! *shape*, so it reads without colour vision:
//!
//! * idle: a still orb;
//! * listening: a bigger orb with a halo that grows with your voice;
//! * busy (transcribing or thinking): a smaller orb with a bright comet circling it while its
//!   colours swirl;
//! * speaking: an orb sending out sound-wave rings;
//! * error: a grey disc with an exclamation mark;
//! * off: an empty ring, drawn as a template image so macOS tints it like other icons.
//!
//! Animated states are redrawn about 15 times a second by the tray (see [`IconKind::fps`]); the
//! idle, error and off icons are drawn once, so a waiting Emily costs no CPU for her icon.

use emily_core::AssistantState;

use crate::app_icon::{Rgb, hex, mix, smoothstep};

/// Edge length of the generated icons in pixels. macOS scales menu-bar icons to about 18 points,
/// so 44 px is crisp on Retina displays.
pub const ICON_SIZE: u32 = 44;
/// Samples per axis used for anti-aliasing.
const SUPERSAMPLE: u32 = 4;

const TAU: f32 = std::f32::consts::TAU;

/// Which picture to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    /// Waiting: a still orb.
    Idle,
    /// Recording: a bigger orb whose halo follows the microphone level.
    Listening,
    /// Transcribing or thinking: a smaller orb with a comet circling it.
    Busy,
    /// Speaking: an orb sending out rings.
    Speaking,
    /// Something is wrong: a grey disc with an exclamation mark.
    Error,
    /// Emily is switched off: an empty ring, drawn as a template image.
    Off,
}

impl IconKind {
    /// Only the off icon is a template image (the system tints it for light and dark menu
    /// bars); the others keep their colours. Template images are a macOS idea; elsewhere only
    /// the tests ask.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn is_template(self) -> bool {
        matches!(self, Self::Off)
    }

    /// Frames per second while this icon is shown; `None` for still icons.
    pub fn fps(self) -> Option<u32> {
        match self {
            // The halo follows the voice: a little faster so it feels live.
            Self::Listening => Some(20),
            Self::Busy | Self::Speaking => Some(15),
            Self::Idle | Self::Error | Self::Off => None,
        }
    }
}

/// The icon for an assistant state.
pub fn kind_for(state: &AssistantState) -> IconKind {
    match state {
        AssistantState::Idle => IconKind::Idle,
        AssistantState::Listening => IconKind::Listening,
        AssistantState::Transcribing | AssistantState::Thinking { .. } => IconKind::Busy,
        AssistantState::Speaking => IconKind::Speaking,
        AssistantState::Error(_) => IconKind::Error,
    }
}

/// One moment of an icon: `t` seconds since the state began, and the microphone `level`
/// (0–1, already smoothed by the caller; only used while listening).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub kind: IconKind,
    pub t: f32,
    pub level: f32,
}

impl Frame {
    /// The first (or only) frame of `kind`.
    pub fn still(kind: IconKind) -> Self {
        Self {
            kind,
            t: 0.0,
            level: 0.0,
        }
    }
}

// The overlay's palette (see overlay.html: --a, --b, --c).
fn violet() -> Rgb {
    hex(0x6a5cff)
}
fn cyan() -> Rgb {
    hex(0x29c7ff)
}
fn pink() -> Rgb {
    hex(0xff5fa8)
}
const WHITE: Rgb = [1.0, 1.0, 1.0];

/// Premultiplied colour + alpha.
#[derive(Clone, Copy)]
struct Px {
    c: Rgb,
    a: f32,
}

impl Px {
    const CLEAR: Self = Self {
        c: [0.0; 3],
        a: 0.0,
    };

    /// Paint `colour` with opacity `alpha` over `self`.
    fn over(self, colour: Rgb, alpha: f32) -> Self {
        let alpha = alpha.clamp(0.0, 1.0);
        let keep = 1.0 - alpha;
        Self {
            c: [
                colour[0] * alpha + self.c[0] * keep,
                colour[1] * alpha + self.c[1] * keep,
                colour[2] * alpha + self.c[2] * keep,
            ],
            a: alpha + self.a * keep,
        }
    }
}

/// The radius of the orb for a frame, in icon units (the icon is 1 x 1).
fn orb_radius(f: &Frame) -> f32 {
    match f.kind {
        IconKind::Idle => 0.33,
        IconKind::Listening => {
            0.33 + 0.07 * f.level.clamp(0.0, 1.0) + 0.008 * (f.t * TAU / 1.6).sin()
        }
        IconKind::Busy => 0.27,
        IconKind::Speaking => 0.29 + 0.015 * (f.t * TAU / 0.9).sin(),
        IconKind::Error => 0.38,
        IconKind::Off => 0.0,
    }
}

/// How far the orb's colours have turned (radians): they swirl while Emily works.
fn swirl(f: &Frame) -> f32 {
    match f.kind {
        IconKind::Busy => f.t * TAU / 2.4,
        IconKind::Speaking => f.t * TAU / 6.0,
        IconKind::Listening => f.t * TAU / 9.0,
        _ => 0.0,
    }
}

/// The colour of the orb's surface at `(u, v)`, the offset from its centre divided by its
/// radius (so `u² + v² <= 1`). Same recipe as the app icon and the overlay's CSS.
fn orb_surface(u: f32, v: f32, turn: f32) -> Rgb {
    let d = u.hypot(v);
    // The colour lobes turn; the light (highlight and rim) stays put, like a real sphere.
    let (s, c) = turn.sin_cos();
    let (ru, rv) = (u * c - v * s, u * s + v * c);
    let mut col = mix(violet(), cyan(), (ru + rv) * 0.35 + 0.5);
    let lobe = |col: Rgb, lx: f32, ly: f32, radius: f32, colour: Rgb, strength: f32| {
        let dist = (ru - lx).hypot(rv - ly);
        let w = (1.0 - dist / radius).clamp(0.0, 1.0).powf(1.5);
        mix(col, colour, w * strength)
    };
    col = lobe(col, 0.45, 0.55, 0.75, pink(), 0.7);
    col = lobe(col, -0.45, 0.4, 0.9, cyan(), 0.85);
    // A soft shadow low on the sphere, then the highlight and a thin bright rim.
    col = mix(
        col,
        hex(0x2b2470),
        smoothstep(0.55, 1.0, d) * v.max(0.0) * 0.45,
    );
    let spot = (1.0 - (u + 0.36).hypot(v + 0.40) / 0.62).clamp(0.0, 1.0);
    col = mix(col, WHITE, spot.powf(1.6) * 0.85);
    mix(col, WHITE, smoothstep(0.86, 1.0, d) * 0.30)
}

/// One sample of a frame at `(x, y)` in `0..1`.
fn shade(f: &Frame, x: f32, y: f32) -> Px {
    let (dx, dy) = (x - 0.5, y - 0.5);
    let r = dx.hypot(dy);
    let mut px = Px::CLEAR;
    match f.kind {
        IconKind::Off => {
            if (0.27..=0.37).contains(&r) {
                px = px.over([0.0; 3], 1.0);
            }
            return px;
        }
        IconKind::Error => {
            let bar = (0.46..=0.54).contains(&x) && (0.24..=0.58).contains(&y);
            let dot = (x - 0.5).hypot(y - 0.71) <= 0.06;
            if r <= 0.38 && !bar && !dot {
                let col = mix(hex(0xa1a1a8), hex(0x5c5c63), (dy / 0.38 + 1.0) / 2.0);
                px = px.over(col, 1.0);
            }
            return px;
        }
        _ => {}
    }

    let radius = orb_radius(f);
    // Behind the orb: a halo (listening, speaking), rings (speaking) or a comet (busy).
    match f.kind {
        IconKind::Listening => {
            let strength = 0.22 + 0.6 * f.level.clamp(0.0, 1.0);
            let glow = (-((r - radius) / 0.075).powi(2)).exp() * strength;
            if r > radius {
                px = px.over(mix(violet(), cyan(), 0.55), glow);
            }
        }
        IconKind::Speaking => {
            for k in 0..2 {
                let phase = (f.t / 1.5 + k as f32 * 0.5).fract();
                let ring_r = radius + phase * (0.49 - radius);
                let fade = (1.0 - phase).powf(1.4) * 0.9;
                let ring = 1.0 - smoothstep(0.012, 0.03, (r - ring_r).abs());
                px = px.over(mix(cyan(), pink(), phase), ring * fade);
            }
        }
        IconKind::Busy => {
            const ORBIT: f32 = 0.42;
            let band = 1.0 - smoothstep(0.024, 0.045, (r - ORBIT).abs());
            if band > 0.0 {
                // Screen angle of this point, and how far it trails behind the comet's head.
                let head = f.t * TAU / 1.1;
                let angle = dy.atan2(dx);
                let behind = (head - angle).rem_euclid(TAU);
                // The head is bright cyan, the tail fades through violet; colours that show on
                // light and dark menu bars alike.
                let tail = (-behind / 1.0).exp() * (1.0 - smoothstep(2.2, 2.8, behind));
                let colour = mix(cyan(), violet(), (behind / 1.4).min(1.0));
                px = px.over(colour, band * tail);
            }
        }
        _ => {}
    }
    if r <= radius {
        px = px.over(orb_surface(dx / radius, dy / radius, swirl(f)), 1.0);
    }
    px
}

/// Render `frame` as a straight-alpha RGBA buffer of `size` x `size` pixels.
pub fn render_frame(frame: &Frame, size: u32) -> Vec<u8> {
    let n = SUPERSAMPLE;
    let samples = (n * n) as f32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut c, mut a) = ([0.0f32; 3], 0.0f32);
            for sy in 0..n {
                for sx in 0..n {
                    let x = (px as f32 + (sx as f32 + 0.5) / n as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / n as f32) / size as f32;
                    let s = shade(frame, x, y);
                    for i in 0..3 {
                        c[i] += s.c[i];
                    }
                    a += s.a;
                }
            }
            let alpha = a / samples;
            let straight = |v: f32| {
                if alpha <= 0.0 {
                    0
                } else {
                    ((v / samples / alpha).clamp(0.0, 1.0) * 255.0).round() as u8
                }
            };
            out.extend_from_slice(&[
                straight(c[0]),
                straight(c[1]),
                straight(c[2]),
                (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
            ]);
        }
    }
    out
}

/// Render the first frame of `kind`.
#[cfg(test)]
pub fn render(kind: IconKind, size: u32) -> Vec<u8> {
    render_frame(&Frame::still(kind), size)
}

/// Smooths the microphone level for the listening halo: rises at once, falls gently, so the
/// halo breathes with the voice instead of flickering.
#[derive(Debug, Default, Clone, Copy)]
pub struct LevelFollower {
    shown: f32,
}

impl LevelFollower {
    /// Feed a new level (0–1); returns the level to draw.
    pub fn push(&mut self, level: f32) -> f32 {
        let level = level.clamp(0.0, 1.0);
        self.shown = if level > self.shown {
            level
        } else {
            self.shown * 0.82 + level * 0.18
        };
        self.shown
    }

    /// Let the level fall towards zero between microphone updates.
    pub fn decay(&mut self) -> f32 {
        self.shown *= 0.9;
        self.shown
    }

    pub fn reset(&mut self) {
        self.shown = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(buf: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    const ALL: [IconKind; 6] = [
        IconKind::Idle,
        IconKind::Listening,
        IconKind::Busy,
        IconKind::Speaking,
        IconKind::Error,
        IconKind::Off,
    ];

    #[test]
    fn buffers_have_the_right_size() {
        for kind in ALL {
            assert_eq!(
                render(kind, ICON_SIZE).len(),
                (ICON_SIZE * ICON_SIZE * 4) as usize
            );
            assert_eq!(render(kind, 22).len(), 22 * 22 * 4);
        }
    }

    #[test]
    fn corners_are_transparent_and_centres_are_painted() {
        let s = ICON_SIZE;
        for kind in ALL {
            for t in [0.0, 0.37, 1.2] {
                let f = Frame {
                    kind,
                    t,
                    level: 1.0,
                };
                let buf = render_frame(&f, s);
                assert_eq!(pixel(&buf, s, 0, 0)[3], 0, "{kind:?} t={t}");
                assert_eq!(pixel(&buf, s, s - 1, s - 1)[3], 0, "{kind:?} t={t}");
            }
        }
        for kind in [
            IconKind::Idle,
            IconKind::Listening,
            IconKind::Busy,
            IconKind::Speaking,
        ] {
            assert_eq!(pixel(&render(kind, s), s, s / 2, s / 2)[3], 255, "{kind:?}");
        }
    }

    #[test]
    fn the_orb_is_colourful_with_a_highlight() {
        let s = ICON_SIZE;
        let buf = render(IconKind::Idle, s);
        let centre = pixel(&buf, s, s / 2, s / 2);
        // Violet-blue in the middle, not grey or black.
        assert!(centre[2] > centre[1] && centre[2] > 150, "{centre:?}");
        // The top-left highlight is brighter than the bottom-right.
        let lum = |p: [u8; 4]| p[0] as u32 + p[1] as u32 + p[2] as u32;
        let hi = pixel(&buf, s, (s as f32 * 0.4) as u32, (s as f32 * 0.38) as u32);
        let lo = pixel(&buf, s, (s as f32 * 0.6) as u32, (s as f32 * 0.66) as u32);
        assert!(lum(hi) > lum(lo), "{hi:?} vs {lo:?}");
    }

    #[test]
    fn error_icon_has_an_exclamation_mark_cutout() {
        let s = ICON_SIZE;
        let buf = render(IconKind::Error, s);
        assert_eq!(pixel(&buf, s, s / 2, (s as f32 * 0.4) as u32)[3], 0);
        assert_eq!(pixel(&buf, s, (s as f32 * 0.3) as u32, s / 2)[3], 255);
    }

    #[test]
    fn edges_are_anti_aliased() {
        let s = ICON_SIZE;
        let buf = render(IconKind::Idle, s);
        let partial = buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0 && p[3] < 255)
            .count();
        assert!(partial > 20, "expected smooth edges, got {partial}");
    }

    #[test]
    fn every_state_has_a_distinct_picture() {
        let s = ICON_SIZE;
        let pics: Vec<Vec<u8>> = ALL.iter().map(|k| render(*k, s)).collect();
        for i in 0..pics.len() {
            for j in i + 1..pics.len() {
                assert_ne!(pics[i], pics[j], "{:?} vs {:?}", ALL[i], ALL[j]);
            }
        }
    }

    #[test]
    fn animated_states_move_and_still_ones_do_not() {
        let s = 22;
        for kind in ALL {
            let a = render_frame(&Frame::still(kind), s);
            let b = render_frame(
                &Frame {
                    kind,
                    t: 0.4,
                    level: 0.0,
                },
                s,
            );
            assert_eq!(kind.fps().is_some(), a != b, "{kind:?}");
        }
    }

    #[test]
    fn the_listening_halo_grows_with_the_voice() {
        let s = ICON_SIZE;
        let painted = |level| {
            let f = Frame {
                kind: IconKind::Listening,
                t: 0.0,
                level,
            };
            render_frame(&f, s)
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[3] as u32)
                .sum::<u32>()
        };
        assert!(painted(1.0) > painted(0.0) + 20_000);
    }

    #[test]
    fn the_level_rises_fast_and_falls_slowly() {
        let mut f = LevelFollower::default();
        assert_eq!(f.push(0.8), 0.8);
        let after = f.push(0.0);
        assert!(after > 0.5 && after < 0.8, "{after}");
        assert!(f.decay() < after);
        f.reset();
        assert_eq!(f.push(0.0), 0.0);
    }

    #[test]
    fn state_mapping_and_template_flag() {
        assert_eq!(kind_for(&AssistantState::Idle), IconKind::Idle);
        assert_eq!(kind_for(&AssistantState::Listening), IconKind::Listening);
        assert_eq!(kind_for(&AssistantState::Transcribing), IconKind::Busy);
        assert_eq!(
            kind_for(&AssistantState::Thinking {
                tool: Some("x".into())
            }),
            IconKind::Busy
        );
        assert_eq!(kind_for(&AssistantState::Speaking), IconKind::Speaking);
        assert_eq!(
            kind_for(&AssistantState::Error("e".into())),
            IconKind::Error
        );
        assert!(IconKind::Off.is_template());
        assert!(!IconKind::Idle.is_template());
        assert!(!IconKind::Listening.is_template());
    }
}
