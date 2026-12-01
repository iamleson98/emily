//! The orb: how it moves ([`OrbAnim`]) and what it is made of ([`scene`]), both pure.
//!
//! The old page drew the orb with CSS: radial gradients, a blurred glow, a rotating conic arc and
//! a few keyframe animations. gpui has quads, blurred shadows, linear gradients and filled
//! polygons, so the orb is rebuilt from those:
//!
//! * a radial gradient is a stack of concentric discs ([`radial_steps`]);
//! * a gradient that must stay inside the orb is clipped to it as a polygon ([`lens`]);
//! * the glow and the orb's shadow are blurred discs;
//! * the spinning arc is a fan of thin wedges that fade towards the tail.
//!
//! Everything is a function of the time it is asked about, in points relative to the orb's
//! centre. The view only has to paint the [`Shape`]s.

use std::time::{Duration, Instant};

use gpui_kit::Rgba;

use super::motion::{EASE, EASE_OUT, Tween, back_and_forth, cycle_phase, smooth_level};
use super::palette::{Palette, faded, with_alpha};
use super::protocol::Orb;

/// A point relative to the orb's centre, in points. Y grows downwards.
pub type P = (f32, f32);

/// The orb's radius (the orb is 56 pt wide).
pub const RADIUS: f32 = 28.0;
/// How long the orb takes to change its brightness and colour when its state changes.
const SETTLE_TIME: Duration = Duration::from_millis(400);
/// How long the orb takes to swell when the pointer is over it.
const HOVER_TIME: Duration = Duration::from_millis(200);
/// How much the orb swells under the pointer.
const HOVER_SCALE: f32 = 1.06;
/// One ripple of the wake word's pulse.
const PULSE_TIME: Duration = Duration::from_millis(700);
/// One ripple of the speaking orb, and the delay between the three of them.
const RIPPLE_TIME: Duration = Duration::from_millis(2100);
const RIPPLE_GAP: Duration = Duration::from_millis(700);
/// The wake word's ripple, and the speaking ripples, grow from the orb's size to this.
const RIPPLE_GROWTH: f32 = 0.75;
/// How bright a fresh ripple is.
const RIPPLE_ALPHA: f32 = 0.55;
/// How long the bright arc of a thinking orb takes to fade in.
const SPIN_FADE_IN: Duration = Duration::from_millis(300);

/// The orb's motion over time.
#[derive(Debug, Clone)]
pub struct OrbAnim {
    mode: Orb,
    /// The state began at this moment (the cycles of the animations count from here).
    since: Instant,
    level_target: f32,
    level_shown: f32,
    level_at: Instant,
    glow: Tween,
    core: Tween,
    saturation: Tween,
    hue: Tween,
    hover: Tween,
    pulse_since: Option<Instant>,
    /// Reduced motion: no cycles, no ripples, no spinning.
    calm: bool,
}

/// What the orb's state settles to: glow brightness, core brightness, saturation, hue turn.
fn resting_look(orb: Orb) -> (f32, f32, f32, f32) {
    match orb {
        Orb::Idle => (0.1, 0.45, 0.5, 0.0),
        Orb::Listening => (0.45, 1.0, 1.0, 0.0),
        Orb::Thinking => (0.5, 1.0, 1.0, 0.0),
        Orb::Speaking => (0.55, 1.0, 1.0, 0.0),
        Orb::FollowUp => (0.18, 0.55, 0.7, 0.0),
        Orb::Notice => (0.4, 1.0, 1.3, 150.0),
    }
}

/// Does the orb follow the microphone level in this state?
fn follows_level(orb: Orb) -> bool {
    matches!(orb, Orb::Listening | Orb::FollowUp)
}

/// Does the orb move by itself in this state, without anything changing?
fn cycles(orb: Orb) -> bool {
    matches!(orb, Orb::Thinking | Orb::Speaking | Orb::FollowUp)
}

impl OrbAnim {
    /// A resting, dim orb. `calm` turns the continuous animations off (reduced motion).
    pub fn new(now: Instant, calm: bool) -> Self {
        let (glow, core, saturation, hue) = resting_look(Orb::Idle);
        Self {
            mode: Orb::Idle,
            since: now,
            level_target: 0.0,
            level_shown: 0.0,
            level_at: now,
            glow: Tween::at_rest(glow, now),
            core: Tween::at_rest(core, now),
            saturation: Tween::at_rest(saturation, now),
            hue: Tween::at_rest(hue, now),
            hover: Tween::at_rest(1.0, now),
            pulse_since: None,
            calm,
        }
    }

    /// Turn the reduced-motion setting on or off.
    pub fn set_calm(&mut self, calm: bool) {
        self.calm = calm;
    }

    /// The orb's state changed (or was repeated).
    pub fn set_mode(&mut self, orb: Orb, now: Instant) {
        if orb == self.mode {
            return;
        }
        self.mode = orb;
        self.since = now;
        let (glow, core, saturation, hue) = resting_look(orb);
        self.glow.retarget(glow, now, SETTLE_TIME, EASE);
        self.core.retarget(core, now, SETTLE_TIME, EASE);
        self.saturation.retarget(saturation, now, SETTLE_TIME, EASE);
        self.hue.retarget(hue, now, SETTLE_TIME, EASE);
        if !follows_level(orb) {
            self.level_target = 0.0;
        }
    }

    /// The microphone level (0..1; anything else counts as silence).
    pub fn set_level(&mut self, level: f32, now: Instant) {
        self.step(now);
        self.level_target = if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    /// The wake word was heard: one ripple leaves the orb.
    pub fn pulse(&mut self, now: Instant) {
        self.pulse_since = Some(now);
    }

    /// The pointer is over the orb, or left it.
    pub fn set_hover(&mut self, over: bool, now: Instant) {
        let to = if over { HOVER_SCALE } else { 1.0 };
        self.hover.retarget(to, now, HOVER_TIME, EASE);
    }

    /// Move the smoothed level on to `now`.
    pub fn step(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.level_at);
        self.level_at = now;
        self.level_shown = smooth_level(self.level_shown, self.level_target, dt);
    }

    /// Does the orb still change from one moment to the next? (Whether it is on screen is the
    /// caller's business.)
    pub fn is_moving(&self, now: Instant) -> bool {
        (!self.calm && cycles(self.mode))
            || self.level_shown != self.level_target
            || [self.glow, self.core, self.saturation, self.hue, self.hover]
                .iter()
                .any(|t| t.is_running(now))
            || self
                .pulse_since
                .is_some_and(|at| now.saturating_duration_since(at) < PULSE_TIME)
    }

    /// The orb at `now`. Call [`OrbAnim::step`] first.
    pub fn look(&self, now: Instant) -> OrbLook {
        let t = now.saturating_duration_since(self.since);
        let level = self.level_shown;
        let moving = !self.calm;
        let mut look = OrbLook {
            scale: self.hover.value(now),
            glow_scale: 0.9 + level * 0.55,
            glow_opacity: self.glow.value(now)
                + if self.mode == Orb::Listening {
                    level * 0.5
                } else {
                    0.0
                },
            warn_glow: self.mode == Orb::Notice,
            core_scale: 1.0 + level * 0.28,
            core_opacity: self.core.value(now),
            core_turn: 0.0,
            saturation: self.saturation.value(now),
            hue: self.hue.value(now),
            spin: None,
            rings: Vec::new(),
        };
        if moving {
            match self.mode {
                Orb::Thinking => {
                    look.glow_scale =
                        back_and_forth(cycle_phase(t, Duration::from_millis(2400)), 0.95, 1.12);
                    look.core_scale = 1.0;
                    look.core_turn = cycle_phase(t, Duration::from_millis(3400)) * 360.0;
                    look.spin = Some(Spin {
                        angle: cycle_phase(t, Duration::from_millis(1400)) * 360.0,
                        opacity: (t.as_secs_f32() / SPIN_FADE_IN.as_secs_f32()).min(1.0),
                    });
                }
                Orb::Speaking => {
                    look.core_scale =
                        back_and_forth(cycle_phase(t, Duration::from_millis(1800)), 0.97, 1.06);
                    for i in 0..3 {
                        let delay = RIPPLE_GAP * i;
                        if let Some(into) = t.checked_sub(delay) {
                            look.rings.push(ripple(cycle_phase(into, RIPPLE_TIME)));
                        }
                    }
                }
                Orb::FollowUp => {
                    let phase = cycle_phase(t, Duration::from_millis(3200));
                    look.core_scale = back_and_forth(phase, 0.95, 1.0);
                    look.core_opacity = back_and_forth(phase, 0.4, 0.62);
                }
                Orb::Idle | Orb::Listening | Orb::Notice => {}
            }
            if let Some(at) = self.pulse_since {
                let into = now.saturating_duration_since(at);
                if into < PULSE_TIME {
                    look.rings
                        .push(ripple(into.as_secs_f32() / PULSE_TIME.as_secs_f32()));
                }
            }
        }
        look
    }
}

/// A ripple `x` (0..1) of the way through: it grows and fades out.
fn ripple(x: f32) -> Ring {
    let p = EASE_OUT.at(x);
    Ring {
        scale: 1.0 + RIPPLE_GROWTH * p,
        opacity: RIPPLE_ALPHA * (1.0 - p),
    }
}

/// A ripple leaving the orb.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ring {
    /// Its size relative to the orb.
    pub scale: f32,
    /// How visible it is.
    pub opacity: f32,
}

/// The bright arc circling a thinking orb.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spin {
    /// Where the arc's head has got to, in degrees clockwise from the top.
    pub angle: f32,
    /// How visible the arc is.
    pub opacity: f32,
}

/// The orb at one moment, in numbers.
#[derive(Debug, Clone, PartialEq)]
pub struct OrbLook {
    /// The whole orb's size (it swells under the pointer).
    pub scale: f32,
    /// The glow's size relative to its resting size.
    pub glow_scale: f32,
    /// The glow's brightness.
    pub glow_opacity: f32,
    /// The glow is warm (a message is shown) rather than cool.
    pub warn_glow: bool,
    /// The core's size relative to the orb.
    pub core_scale: f32,
    /// The core's brightness.
    pub core_opacity: f32,
    /// How far the core's colours have turned, in degrees clockwise.
    pub core_turn: f32,
    /// The core's colour saturation (1 is unchanged).
    pub saturation: f32,
    /// How far the core's hue is turned, in degrees.
    pub hue: f32,
    /// The bright arc, while thinking.
    pub spin: Option<Spin>,
    /// The ripples leaving the orb.
    pub rings: Vec<Ring>,
}

// ---------------------------------------------------------------------------------------------
// What the orb is made of.

/// One thing to paint, in order from the back to the front. Coordinates are relative to the
/// orb's centre.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    /// A disc with a soft edge: the glow, and the orb's shadow.
    Blurred {
        /// The disc's radius before blurring.
        radius: f32,
        /// How far it is moved.
        offset: P,
        /// The blur (a CSS blur radius).
        blur: f32,
        /// Its colour.
        color: Rgba,
    },
    /// A disc around the centre, filled with a gradient between two colours.
    Disc {
        /// The radius.
        radius: f32,
        /// The gradient's direction, in degrees clockwise from "up".
        angle: f32,
        /// The colour at the start.
        from: Rgba,
        /// The colour at the end.
        to: Rgba,
    },
    /// A circle line (a ripple).
    Ring {
        /// The outer radius.
        radius: f32,
        /// The line's width, inside the radius.
        width: f32,
        /// The colour.
        color: Rgba,
    },
    /// A flat-coloured polygon (a slice of a gradient, a wedge of the arc).
    Polygon {
        /// The corners.
        points: Vec<P>,
        /// The colour.
        color: Rgba,
    },
}

/// Concentric discs that together look like a radial gradient: full colour at the centre,
/// fading linearly to nothing at `radius`. Returns `(radius, alpha)` pairs from the largest disc
/// to the smallest, to be painted in that order. Each disc's alpha is chosen so that, once the
/// discs outside it are painted, the ring it covers has the gradient's alpha at its middle.
pub fn radial_steps(radius: f32, steps: usize, peak: f32) -> Vec<(f32, f32)> {
    let steps = steps.max(1);
    let mut out = Vec::with_capacity(steps);
    let mut outer_alpha = 0.0_f32;
    for i in (1..=steps).rev() {
        let mid = (i as f32 - 0.5) / steps as f32;
        // Wanted alpha of this ring: the gradient at its middle.
        let want = (peak * (1.0 - mid)).clamp(0.0, 0.999);
        // `over` compositing: 1 - want = (1 - own) * (1 - outer_alpha).
        let own = 1.0 - (1.0 - want) / (1.0 - outer_alpha);
        out.push((radius * i as f32 / steps as f32, own.max(0.0)));
        outer_alpha = outer_alpha.max(want);
    }
    out
}

fn distance(a: P, b: P) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// Rotate `p` about the centre by `degrees` clockwise (the Y axis points down).
pub fn rotate(p: P, degrees: f32) -> P {
    let (sin, cos) = degrees.to_radians().sin_cos();
    (p.0 * cos - p.1 * sin, p.0 * sin + p.1 * cos)
}

/// The point on a circle `degrees` clockwise from the top.
fn on_circle(centre: P, radius: f32, degrees: f32) -> P {
    let (sin, cos) = degrees.to_radians().sin_cos();
    (centre.0 + radius * sin, centre.1 - radius * cos)
}

/// The corners of a circle as a polygon.
fn circle_polygon(centre: P, radius: f32, corners: usize) -> Vec<P> {
    (0..corners)
        .map(|i| on_circle(centre, radius, 360.0 * i as f32 / corners as f32))
        .collect()
}

/// The overlap of two discs `(centre, radius)` as a convex polygon (empty when they do not
/// touch). A gradient disc that sticks out of the orb is cut to the orb this way, since gpui
/// can only clip to rectangles.
pub fn lens(a: (P, f32), b: (P, f32)) -> Vec<P> {
    const CORNERS: usize = 48;
    let d = distance(a.0, b.0);
    if d >= a.1 + b.1 {
        return Vec::new();
    }
    if d + a.1 <= b.1 {
        return circle_polygon(a.0, a.1, CORNERS);
    }
    if d + b.1 <= a.1 {
        return circle_polygon(b.0, b.1, CORNERS);
    }
    let mut points: Vec<P> = Vec::new();
    for p in circle_polygon(a.0, a.1, CORNERS) {
        if distance(p, b.0) <= b.1 {
            points.push(p);
        }
    }
    for p in circle_polygon(b.0, b.1, CORNERS) {
        if distance(p, a.0) <= a.1 {
            points.push(p);
        }
    }
    // The two points where the circles cross.
    let along = (d * d + a.1 * a.1 - b.1 * b.1) / (2.0 * d);
    let half = (a.1 * a.1 - along * along).max(0.0).sqrt();
    let (ux, uy) = ((b.0.0 - a.0.0) / d, (b.0.1 - a.0.1) / d);
    let base = (a.0.0 + along * ux, a.0.1 + along * uy);
    points.push((base.0 - half * uy, base.1 + half * ux));
    points.push((base.0 + half * uy, base.1 - half * ux));
    // The overlap is convex: order its points by angle around their average.
    let n = points.len() as f32;
    let mid = (
        points.iter().map(|p| p.0).sum::<f32>() / n,
        points.iter().map(|p| p.1).sum::<f32>() / n,
    );
    points.sort_by(|p, q| {
        let (pa, qa) = (
            (p.1 - mid.1).atan2(p.0 - mid.0),
            (q.1 - mid.1).atan2(q.0 - mid.0),
        );
        pa.total_cmp(&qa)
    });
    points
}

/// The area of a simple polygon.
#[cfg(test)]
fn area(points: &[P]) -> f32 {
    let mut sum = 0.0;
    for i in 0..points.len() {
        let (p, q) = (points[i], points[(i + 1) % points.len()]);
        sum += p.0 * q.1 - q.0 * p.1;
    }
    sum.abs() / 2.0
}

/// A slice of a ring between two radii, from one angle to another (degrees clockwise from the
/// top).
fn wedge(inner: f32, outer: f32, from: f32, to: f32) -> Vec<P> {
    let o = (0.0, 0.0);
    vec![
        on_circle(o, inner, from),
        on_circle(o, outer, from),
        on_circle(o, outer, to),
        on_circle(o, inner, to),
    ]
}

/// The brightness of the thinking arc `degrees` clockwise from where its head started: nothing
/// up to 72 degrees, brightening to 0.85 at 223, gone by 252 (the page's conic gradient).
pub fn arc_alpha(degrees: f32) -> f32 {
    let d = degrees.rem_euclid(360.0);
    if d <= 72.0 || d >= 252.0 {
        0.0
    } else if d <= 223.2 {
        0.85 * (d - 72.0) / (223.2 - 72.0)
    } else {
        0.85 * (252.0 - d) / (252.0 - 223.2)
    }
}

/// A colour as the page's `filter: hue-rotate(hue) saturate(saturation)` would show it.
pub fn filtered(c: Rgba, hue: f32, saturation: f32) -> Rgba {
    let (sin, cos) = hue.to_radians().sin_cos();
    let rotate_hue = [
        [
            0.213 + cos * 0.787 - sin * 0.213,
            0.715 - cos * 0.715 - sin * 0.715,
            0.072 - cos * 0.072 + sin * 0.928,
        ],
        [
            0.213 - cos * 0.213 + sin * 0.143,
            0.715 + cos * 0.285 + sin * 0.140,
            0.072 - cos * 0.072 - sin * 0.283,
        ],
        [
            0.213 - cos * 0.213 - sin * 0.787,
            0.715 - cos * 0.715 + sin * 0.715,
            0.072 + cos * 0.928 + sin * 0.072,
        ],
    ];
    let s = saturation;
    let saturate = [
        [0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s],
        [0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s],
        [0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s],
    ];
    let apply = |m: &[[f32; 3]; 3], v: [f32; 3]| {
        [0, 1, 2].map(|row| m[row][0] * v[0] + m[row][1] * v[1] + m[row][2] * v[2])
    };
    let v = apply(&saturate, apply(&rotate_hue, [c.r, c.g, c.b]));
    Rgba {
        r: v[0].clamp(0.0, 1.0),
        g: v[1].clamp(0.0, 1.0),
        b: v[2].clamp(0.0, 1.0),
        a: c.a,
    }
}

/// Gradient discs of the core, from the page: `(centre, radius, which colour, peak alpha)` for a
/// 56 pt orb, centre relative to the orb's centre.
const BLOB_B: (P, f32) = ((-11.2, 11.2), 34.4);
const BLOB_C: (P, f32) = ((11.2, 15.68), 35.2);
const HIGHLIGHT: (P, f32) = ((-10.08, -12.32), 21.07);
/// How many discs one gradient is made of.
const GRADIENT_STEPS: usize = 7;
/// The thinking arc: the ring it runs on, and how many wedges it is made of.
const ARC_INNER: f32 = 21.8;
const ARC_WEDGES: usize = 36;

/// The pieces the orb is painted from, back to front, for `look`.
pub fn scene(look: &OrbLook, palette: &Palette) -> Vec<Shape> {
    let s = look.scale;
    let mut shapes = Vec::new();

    // The glow: the page blurs a radial gradient by 14 pt; a blurred disc is the same thing.
    let glow = if look.warn_glow {
        mix(palette.warn, palette.c)
    } else {
        mix(palette.b, palette.a)
    };
    shapes.push(Shape::Blurred {
        radius: 30.0 * look.glow_scale * s,
        offset: (0.0, 0.0),
        blur: 28.0 * s,
        color: with_alpha(glow, look.glow_opacity.clamp(0.0, 1.0)),
    });

    for ring in &look.rings {
        shapes.push(Shape::Ring {
            radius: RADIUS * ring.scale * s,
            width: 2.0,
            color: with_alpha(palette.b, ring.opacity.clamp(0.0, 1.0)),
        });
    }

    // The core.
    let k = look.core_scale * s;
    let radius = RADIUS * k;
    let alpha = look.core_opacity.clamp(0.0, 1.0);
    let tint = |c: Rgba| faded(filtered(c, look.hue, look.saturation), alpha);
    shapes.push(Shape::Blurred {
        radius,
        offset: (0.0, 4.0 * s),
        blur: 14.0 * s,
        color: faded(palette.shadow, alpha),
    });
    shapes.push(Shape::Disc {
        radius,
        angle: 135.0 + look.core_turn,
        from: tint(palette.a),
        to: tint(palette.b),
    });
    let core = ((0.0, 0.0), radius);
    let white = Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    // The page lists the highlight first, so it is on top: paint it last.
    for (blob, colour, peak) in [
        (BLOB_B, palette.b, 1.0),
        (BLOB_C, palette.c, 1.0),
        (HIGHLIGHT, white, 0.85),
    ] {
        let centre = rotate((blob.0.0 * k, blob.0.1 * k), look.core_turn);
        let colour = filtered(colour, look.hue, look.saturation);
        for (r, a) in radial_steps(blob.1 * k, GRADIENT_STEPS, peak) {
            let points = lens((centre, r), core);
            if points.len() >= 3 && a > 0.0 {
                shapes.push(Shape::Polygon {
                    points,
                    color: with_alpha(colour, a * alpha),
                });
            }
        }
    }
    shapes.push(Shape::Ring {
        radius: radius - 0.5 * s,
        width: 1.0,
        color: with_alpha(white, 0.35 * alpha),
    });

    // The thinking arc: a comet whose tail trails behind its head.
    if let Some(spin) = look.spin {
        let step = 180.0 / ARC_WEDGES as f32;
        for i in 0..ARC_WEDGES {
            let from = 72.0 + step * i as f32;
            let a = arc_alpha(from + step / 2.0) * spin.opacity;
            if a <= 0.0 {
                continue;
            }
            let points = wedge(
                ARC_INNER * s,
                RADIUS * s,
                from + spin.angle,
                from + step + spin.angle,
            );
            shapes.push(Shape::Polygon {
                points,
                color: with_alpha(white, a),
            });
        }
    }
    shapes
}

/// The colour halfway between two.
fn mix(a: Rgba, b: Rgba) -> Rgba {
    Rgba {
        r: (a.r + b.r) / 2.0,
        g: (a.g + b.g) / 2.0,
        b: (a.b + b.b) / 2.0,
        a: 1.0,
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn palette() -> Palette {
        Palette::new(false)
    }

    fn look_of(mode: Orb, after: Duration) -> OrbLook {
        let t0 = Instant::now();
        let mut anim = OrbAnim::new(t0, false);
        anim.set_mode(mode, t0);
        let now = t0 + after;
        anim.step(now);
        anim.look(now)
    }

    #[test]
    fn a_resting_orb_is_dim_and_does_not_move() {
        let t0 = Instant::now();
        let anim = OrbAnim::new(t0, false);
        assert!(!anim.is_moving(t0 + ms(5)));
        let look = anim.look(t0);
        assert_eq!(look.scale, 1.0);
        assert!(look.core_opacity < 0.5 && look.glow_opacity < 0.2);
        assert!(look.rings.is_empty() && look.spin.is_none());
    }

    #[test]
    fn listening_follows_the_microphone_and_settles_when_it_is_quiet() {
        let t0 = Instant::now();
        let mut anim = OrbAnim::new(t0, false);
        anim.set_mode(Orb::Listening, t0);
        anim.set_level(1.0, t0);
        let mut now = t0;
        for _ in 0..60 {
            now += ms(33);
            anim.step(now);
        }
        let loud = anim.look(now);
        assert!(loud.core_scale > 1.27, "{}", loud.core_scale);
        assert!(loud.glow_scale > 1.4, "{}", loud.glow_scale);
        assert!(loud.glow_opacity > 0.9, "{}", loud.glow_opacity);
        anim.set_level(0.0, now);
        for _ in 0..60 {
            now += ms(33);
            anim.step(now);
        }
        assert!(!anim.is_moving(now), "it must be able to stop");
        assert_eq!(anim.look(now).core_scale, 1.0);
    }

    #[test]
    fn levels_that_make_no_sense_count_as_silence() {
        let t0 = Instant::now();
        let mut anim = OrbAnim::new(t0, false);
        anim.set_mode(Orb::Listening, t0);
        anim.set_level(f32::NAN, t0);
        anim.set_level(7.0, t0);
        assert_eq!(anim.level_target, 1.0);
        anim.set_level(-3.0, t0);
        assert_eq!(anim.level_target, 0.0);
        anim.set_level(f32::INFINITY, t0);
        assert_eq!(anim.level_target, 0.0);
    }

    #[test]
    fn only_listening_and_follow_up_follow_the_level() {
        let t0 = Instant::now();
        let mut anim = OrbAnim::new(t0, false);
        anim.set_mode(Orb::Listening, t0);
        anim.set_level(0.8, t0);
        anim.set_mode(Orb::FollowUp, t0);
        assert_eq!(anim.level_target, 0.8);
        anim.set_mode(Orb::Thinking, t0);
        assert_eq!(anim.level_target, 0.0);
    }

    #[test]
    fn thinking_circles_with_a_bright_arc_and_keeps_moving() {
        let a = look_of(Orb::Thinking, ms(350));
        let b = look_of(Orb::Thinking, ms(700));
        let (sa, sb) = (a.spin.expect("arc"), b.spin.expect("arc"));
        assert!((sa.angle - 90.0).abs() < 1.0, "{}", sa.angle);
        assert!((sb.angle - 180.0).abs() < 1.0, "{}", sb.angle);
        assert_eq!(sb.opacity, 1.0);
        assert!(b.core_turn > a.core_turn);
        let t0 = Instant::now();
        let mut anim = OrbAnim::new(t0, false);
        anim.set_mode(Orb::Thinking, t0);
        assert!(anim.is_moving(t0 + Duration::from_secs(100)));
    }

    #[test]
    fn speaking_sends_out_up_to_three_ripples() {
        assert!(look_of(Orb::Speaking, ms(100)).rings.len() == 1);
        assert!(look_of(Orb::Speaking, ms(900)).rings.len() == 2);
        let full = look_of(Orb::Speaking, ms(1700));
        assert_eq!(full.rings.len(), 3);
        for ring in &full.rings {
            assert!(ring.scale >= 1.0 && ring.scale <= 1.75 + 1e-3);
            assert!((0.0..=0.55).contains(&ring.opacity));
        }
        // A new ripple is as bright as it gets and has not grown yet.
        let fresh = look_of(Orb::Speaking, ms(1));
        assert!((fresh.rings[0].opacity - 0.55).abs() < 0.05);
        assert!((fresh.rings[0].scale - 1.0).abs() < 0.05);
    }

    #[test]
    fn the_wake_word_pulses_once_and_then_stops() {
        let t0 = Instant::now();
        let mut anim = OrbAnim::new(t0, false);
        anim.set_mode(Orb::Listening, t0);
        anim.pulse(t0);
        assert_eq!(anim.look(t0 + ms(100)).rings.len(), 1);
        assert!(anim.is_moving(t0 + ms(100)));
        let settled = t0 + ms(2000);
        assert!(anim.look(settled).rings.is_empty());
        assert!(!anim.is_moving(settled));
    }

    #[test]
    fn follow_up_breathes_dimly() {
        let a = look_of(Orb::FollowUp, Duration::ZERO);
        let b = look_of(Orb::FollowUp, ms(1600));
        assert!((a.core_opacity - 0.4).abs() < 0.02);
        assert!((b.core_opacity - 0.62).abs() < 0.02);
    }

    #[test]
    fn a_message_turns_the_orb_warm() {
        let look = look_of(Orb::Notice, Duration::from_secs(1));
        assert!(look.warn_glow);
        assert_eq!(look.hue, 150.0);
        assert!((look.saturation - 1.3).abs() < 1e-3);
    }

    #[test]
    fn the_orb_swells_under_the_pointer() {
        let t0 = Instant::now();
        let mut anim = OrbAnim::new(t0, false);
        anim.set_hover(true, t0);
        assert!(anim.is_moving(t0 + ms(50)));
        assert!((anim.look(t0 + ms(300)).scale - 1.06).abs() < 1e-4);
        anim.set_hover(false, t0 + ms(300));
        assert_eq!(anim.look(t0 + ms(600)).scale, 1.0);
    }

    #[test]
    fn reduced_motion_keeps_the_orb_still() {
        let t0 = Instant::now();
        let mut anim = OrbAnim::new(t0, true);
        anim.set_mode(Orb::Speaking, t0);
        anim.pulse(t0);
        let now = t0 + Duration::from_secs(3);
        assert!(!anim.is_moving(now));
        let look = anim.look(now);
        assert!(look.rings.is_empty() && look.spin.is_none());
        assert_eq!(look.core_scale, 1.0);
        anim.set_mode(Orb::Thinking, now);
        let look = anim.look(now + Duration::from_secs(3));
        assert!(look.spin.is_none() && look.core_turn == 0.0);
    }

    #[test]
    fn radial_steps_stack_up_to_the_gradient() {
        for (steps, peak) in [(7, 1.0), (7, 0.85), (12, 1.0)] {
            let discs = radial_steps(30.0, steps, peak);
            assert_eq!(discs.len(), steps);
            // Largest first.
            assert!(discs.windows(2).all(|w| w[0].0 > w[1].0));
            assert!((discs[0].0 - 30.0).abs() < 1e-4);
            // Painting them in order composes to the gradient at each ring's middle.
            let mut covered = 0.0_f32;
            for (i, (_, alpha)) in discs.iter().enumerate() {
                assert!((0.0..1.0).contains(alpha), "{alpha}");
                covered = 1.0 - (1.0 - covered) * (1.0 - alpha);
                let ring = steps - i;
                let mid = (ring as f32 - 0.5) / steps as f32;
                let want = peak * (1.0 - mid);
                assert!(
                    (covered - want).abs() < 1e-3,
                    "ring {ring}: {covered} vs {want}"
                );
            }
        }
    }

    #[test]
    fn the_overlap_of_two_discs() {
        let big = ((0.0, 0.0), 28.0);
        // A disc inside the other is itself.
        let inside = lens(((3.0, 0.0), 10.0), big);
        assert!(
            (area(&inside) - PI * 100.0).abs() < 5.0,
            "{}",
            area(&inside)
        );
        // A disc around the other is the inner one.
        assert!((area(&lens(((0.0, 0.0), 40.0), big)) - PI * 784.0).abs() < 25.0);
        // Apart: nothing.
        assert!(lens(((100.0, 0.0), 10.0), big).is_empty());
        // Two discs of radius 10 whose centres are 10 apart overlap in r^2 * 2 * (pi/3 - sqrt(3)/4).
        let one = lens(((0.0, 0.0), 10.0), ((10.0, 0.0), 10.0));
        let want = 100.0 * 2.0 * (PI / 3.0 - 3.0_f32.sqrt() / 4.0);
        assert!((area(&one) - want).abs() < 2.0, "{} vs {want}", area(&one));
        // Everything in the overlap is inside both discs.
        for p in &one {
            assert!(distance(*p, (0.0, 0.0)) <= 10.01 && distance(*p, (10.0, 0.0)) <= 10.01);
        }
    }

    #[test]
    fn the_arc_fades_in_towards_its_head_and_out_after_it() {
        assert_eq!(arc_alpha(0.0), 0.0);
        assert_eq!(arc_alpha(72.0), 0.0);
        assert!(arc_alpha(150.0) > 0.3 && arc_alpha(150.0) < 0.6);
        assert!((arc_alpha(223.2) - 0.85).abs() < 1e-4);
        assert!(arc_alpha(240.0) < 0.5);
        assert_eq!(arc_alpha(252.0), 0.0);
        assert_eq!(arc_alpha(300.0), 0.0);
        // Angles wrap.
        assert!((arc_alpha(360.0 + 223.2) - arc_alpha(223.2)).abs() < 1e-3);
        assert_eq!(arc_alpha(-180.0), arc_alpha(180.0));
    }

    #[test]
    fn the_colour_filters_do_nothing_when_off_and_keep_greys_grey() {
        let c = Rgba {
            r: 0.4,
            g: 0.36,
            b: 1.0,
            a: 0.5,
        };
        let same = filtered(c, 0.0, 1.0);
        assert!((same.r - c.r).abs() < 2e-3 && (same.g - c.g).abs() < 2e-3);
        assert!((same.b - c.b).abs() < 2e-3 && same.a == 0.5);
        let grey = filtered(c, 0.0, 0.0);
        assert!((grey.r - grey.g).abs() < 1e-4 && (grey.g - grey.b).abs() < 1e-4);
        let white = filtered(
            Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
            150.0,
            1.3,
        );
        assert!(white.r > 0.99 && white.g > 0.99 && white.b > 0.99);
        // A hue turn of a full circle is the identity.
        let full = filtered(c, 360.0, 1.0);
        assert!((full.r - c.r).abs() < 2e-3);
    }

    #[test]
    fn rotation_is_clockwise_on_screen() {
        // A point at the right goes down.
        let p = rotate((10.0, 0.0), 90.0);
        assert!(p.0.abs() < 1e-4 && (p.1 - 10.0).abs() < 1e-4);
        // Angles are measured from the top.
        let top = on_circle((0.0, 0.0), 10.0, 0.0);
        assert!(top.0.abs() < 1e-4 && (top.1 + 10.0).abs() < 1e-4);
    }

    #[test]
    fn every_mode_makes_a_sound_scene() {
        let palette = palette();
        for mode in [
            Orb::Idle,
            Orb::Listening,
            Orb::Thinking,
            Orb::Speaking,
            Orb::FollowUp,
            Orb::Notice,
        ] {
            for ms_after in [0, 400, 1234, 5000] {
                let look = look_of(mode, ms(ms_after));
                let shapes = scene(&look, &palette);
                assert!(shapes.len() >= 4, "{mode:?}");
                // The glow comes first, the shadow of the core second to last of the base.
                assert!(matches!(shapes[0], Shape::Blurred { .. }));
                for shape in &shapes {
                    match shape {
                        Shape::Polygon { points, color } => {
                            assert!(points.len() >= 3);
                            assert!(points.iter().all(|p| p.0.is_finite() && p.1.is_finite()));
                            assert!((0.0..=1.0).contains(&color.a), "{mode:?} {}", color.a);
                        }
                        Shape::Blurred { radius, color, .. } => {
                            assert!(*radius > 0.0 && (0.0..=1.0).contains(&color.a));
                        }
                        Shape::Disc { radius, .. } | Shape::Ring { radius, .. } => {
                            assert!(*radius > 0.0 && radius.is_finite());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn gradient_slices_stay_inside_the_core() {
        let palette = palette();
        let mut look = look_of(Orb::Speaking, ms(1000));
        look.core_turn = 33.0;
        let radius = RADIUS * look.core_scale * look.scale;
        let mut slices = 0;
        for shape in scene(&look, &palette) {
            if let Shape::Polygon { points, .. } = shape
                && points.len() > 4
            {
                slices += 1;
                for p in points {
                    assert!(
                        distance(p, (0.0, 0.0)) <= radius + 0.01,
                        "{p:?} vs {radius}"
                    );
                }
            }
        }
        assert!(slices >= 10, "{slices}");
    }

    #[test]
    fn the_arc_is_only_drawn_while_thinking() {
        let palette = palette();
        let wedges = |look: &OrbLook| {
            scene(look, &palette)
                .iter()
                .filter(|s| matches!(s, Shape::Polygon { points, .. } if points.len() == 4))
                .count()
        };
        assert!(wedges(&look_of(Orb::Thinking, ms(1000))) > 10);
        assert_eq!(wedges(&look_of(Orb::Speaking, ms(1000))), 0);
    }

    #[test]
    fn the_whole_orb_scales_with_the_pointer() {
        let palette = palette();
        let mut look = look_of(Orb::Listening, ms(1000));
        let biggest = |look: &OrbLook| {
            scene(look, &palette)
                .iter()
                .filter_map(|s| match s {
                    Shape::Disc { radius, .. } => Some(*radius),
                    _ => None,
                })
                .fold(0.0_f32, f32::max)
        };
        let before = biggest(&look);
        look.scale = 1.06;
        assert!((biggest(&look) / before - 1.06).abs() < 1e-3);
    }
}
