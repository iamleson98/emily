//! Time-based motion, as pure functions of the clock: easing curves, values that glide to a new
//! target, and the repeating cycles of the orb.
//!
//! The overlay has no frame loop of its own. It is asked for the picture "at time T"; these
//! helpers answer from T alone, so a few ticks a second are enough and nothing runs while the
//! picture is still.

use std::time::{Duration, Instant};

/// A CSS `cubic-bezier(x1, y1, x2, y2)` timing function.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Curve(pub f32, pub f32, pub f32, pub f32);

/// CSS `ease`.
pub const EASE: Curve = Curve(0.25, 0.1, 0.25, 1.0);
/// CSS `ease-out`.
pub const EASE_OUT: Curve = Curve(0.0, 0.0, 0.58, 1.0);
/// CSS `ease-in-out`.
pub const EASE_IN_OUT: Curve = Curve(0.42, 0.0, 0.58, 1.0);
/// The card's slide-in: quick start, soft landing.
pub const SETTLE: Curve = Curve(0.2, 0.8, 0.2, 1.0);

impl Curve {
    /// The eased progress for a linear progress `x` in 0..1.
    pub fn at(self, x: f32) -> f32 {
        if x <= 0.0 {
            return 0.0;
        }
        if x >= 1.0 {
            return 1.0;
        }
        let Self(x1, y1, x2, y2) = self;
        // One axis of the bezier through (0,0), (a,b)... (1,1), at parameter t.
        let axis = |t: f32, p1: f32, p2: f32| {
            let u = 1.0 - t;
            3.0 * u * u * t * p1 + 3.0 * u * t * t * p2 + t * t * t
        };
        // Find the parameter whose x is `x` (x grows with t), then read y there.
        let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
        for _ in 0..24 {
            let mid = (lo + hi) / 2.0;
            if axis(mid, x1, x2) < x {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        axis((lo + hi) / 2.0, y1, y2)
    }
}

/// A value that glides from where it is to a new target (a CSS transition).
#[derive(Debug, Clone, Copy)]
pub struct Tween {
    from: f32,
    to: f32,
    since: Instant,
    duration: Duration,
    curve: Curve,
}

impl Tween {
    /// A value at rest.
    pub fn at_rest(value: f32, now: Instant) -> Self {
        Self {
            from: value,
            to: value,
            since: now,
            duration: Duration::ZERO,
            curve: EASE,
        }
    }

    /// The value at `now`.
    pub fn value(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.since);
        if self.duration.is_zero() || elapsed >= self.duration {
            return self.to;
        }
        let x = elapsed.as_secs_f32() / self.duration.as_secs_f32();
        self.from + (self.to - self.from) * self.curve.at(x)
    }

    /// Still moving at `now`.
    pub fn is_running(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) < self.duration
    }

    /// Glide to `to`, starting from the current value. Asking for the target it already has
    /// changes nothing, so the glide in progress is not restarted.
    pub fn retarget(&mut self, to: f32, now: Instant, duration: Duration, curve: Curve) {
        if (to - self.to).abs() < f32::EPSILON {
            return;
        }
        *self = Self {
            from: self.value(now),
            to,
            since: now,
            duration,
            curve,
        };
    }

    /// Jump to `value` at once.
    pub fn set(&mut self, value: f32, now: Instant) {
        *self = Self::at_rest(value, now);
    }
}

/// One cycle of a back-and-forth keyframe animation (`0%, 100% { lo }`, `50% { hi }`, each half
/// eased in and out). `phase` is the position in the cycle, 0..1.
pub fn back_and_forth(phase: f32, lo: f32, hi: f32) -> f32 {
    let phase = phase.rem_euclid(1.0);
    let x = if phase < 0.5 { phase } else { 1.0 - phase } * 2.0;
    lo + (hi - lo) * EASE_IN_OUT.at(x)
}

/// The position in an endlessly repeating cycle of `period`, 0..1, `elapsed` after it began.
pub fn cycle_phase(elapsed: Duration, period: Duration) -> f32 {
    if period.is_zero() {
        return 0.0;
    }
    (elapsed.as_secs_f32() / period.as_secs_f32()).rem_euclid(1.0)
}

/// The microphone level arrives about 15 times a second; this smooths it into fluid motion. It
/// moves `shown` towards `target` by 28 % per 60 Hz frame, whatever the real time step `dt`
/// is, and lands exactly when it is close.
pub fn smooth_level(shown: f32, target: f32, dt: Duration) -> f32 {
    let frames = dt.as_secs_f32() * 60.0;
    let step = 1.0 - 0.72_f32.powf(frames);
    let next = shown + (target - shown) * step;
    if (target - next).abs() < 0.004 {
        target
    } else {
        next
    }
}

/// How far a sentence taller than its box has scrolled, 0..1, `elapsed` after it appeared.
///
/// It glides steadily from the first line to the last over roughly the time speech takes (about
/// 15 characters a second, at least 2.5 s, at most 90 s), and never starts before the first
/// lines have been read (0.7 s).
pub fn follow_progress(elapsed: Duration, chars: usize) -> f32 {
    const LEAD_MS: f32 = 700.0;
    let span_ms = (chars as f32 / 15.0 * 1000.0).clamp(2500.0, 90_000.0);
    ((elapsed.as_secs_f32() * 1000.0 - LEAD_MS) / span_ms).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn curves_start_at_zero_end_at_one_and_never_go_back() {
        for curve in [EASE, EASE_OUT, EASE_IN_OUT, SETTLE] {
            assert!(curve.at(0.0).abs() < 1e-3);
            assert!((curve.at(1.0) - 1.0).abs() < 1e-3);
            let mut last = 0.0;
            for i in 0..=100 {
                let y = curve.at(i as f32 / 100.0);
                assert!(y >= last - 1e-4, "{curve:?} at {i}");
                last = y;
            }
        }
    }

    #[test]
    fn known_points_of_the_css_curves() {
        // `ease` is quick early: about 0.8 at the halfway point.
        assert!((EASE.at(0.5) - 0.8).abs() < 0.02);
        // `ease-in-out` is symmetric.
        assert!((EASE_IN_OUT.at(0.5) - 0.5).abs() < 1e-3);
        // `ease-out` is ahead of linear.
        assert!(EASE_OUT.at(0.25) > 0.25);
    }

    #[test]
    fn a_tween_glides_and_lands_on_its_target() {
        let t0 = Instant::now();
        let mut v = Tween::at_rest(0.0, t0);
        assert!(!v.is_running(t0));
        v.retarget(1.0, t0, ms(400), EASE);
        assert_eq!(v.value(t0), 0.0);
        assert!(v.is_running(t0 + ms(100)));
        let mid = v.value(t0 + ms(200));
        assert!(mid > 0.5 && mid < 1.0, "{mid}");
        assert_eq!(v.value(t0 + ms(400)), 1.0);
        assert!(!v.is_running(t0 + ms(400)));
    }

    #[test]
    fn retargeting_starts_from_where_the_value_is() {
        let t0 = Instant::now();
        let mut v = Tween::at_rest(0.0, t0);
        v.retarget(1.0, t0, ms(400), EASE_IN_OUT);
        let here = v.value(t0 + ms(200));
        v.retarget(0.0, t0 + ms(200), ms(400), EASE_IN_OUT);
        assert!((v.value(t0 + ms(200)) - here).abs() < 1e-4);
        assert_eq!(v.value(t0 + ms(600)), 0.0);
    }

    #[test]
    fn the_same_target_does_not_restart_the_glide() {
        let t0 = Instant::now();
        let mut v = Tween::at_rest(0.0, t0);
        v.retarget(1.0, t0, ms(400), EASE);
        let before = v.value(t0 + ms(100));
        v.retarget(1.0, t0 + ms(100), ms(400), EASE);
        assert_eq!(v.value(t0 + ms(100)), before);
        assert_eq!(v.value(t0 + ms(400)), 1.0);
    }

    #[test]
    fn set_jumps() {
        let t0 = Instant::now();
        let mut v = Tween::at_rest(0.0, t0);
        v.retarget(1.0, t0, ms(400), EASE);
        v.set(0.25, t0 + ms(10));
        assert_eq!(v.value(t0 + ms(10)), 0.25);
        assert!(!v.is_running(t0 + ms(10)));
    }

    #[test]
    fn a_back_and_forth_cycle_returns_to_where_it_began() {
        assert!((back_and_forth(0.0, 0.95, 1.12) - 0.95).abs() < 1e-3);
        assert!((back_and_forth(0.5, 0.95, 1.12) - 1.12).abs() < 1e-3);
        assert!((back_and_forth(1.0, 0.95, 1.12) - 0.95).abs() < 1e-3);
        assert!((back_and_forth(0.25, 0.0, 1.0) - back_and_forth(0.75, 0.0, 1.0)).abs() < 1e-4);
    }

    #[test]
    fn a_cycle_repeats() {
        let p = Duration::from_secs(2);
        assert_eq!(cycle_phase(Duration::ZERO, p), 0.0);
        assert!((cycle_phase(Duration::from_secs(1), p) - 0.5).abs() < 1e-6);
        assert!((cycle_phase(Duration::from_secs(5), p) - 0.5).abs() < 1e-6);
        assert_eq!(cycle_phase(Duration::from_secs(1), Duration::ZERO), 0.0);
    }

    #[test]
    fn the_level_follows_its_target_at_any_frame_rate() {
        // 28 % per 60 Hz frame: the same after one second at 30 Hz or at 60 Hz.
        let (mut a, mut b) = (0.0, 0.0);
        for _ in 0..30 {
            a = smooth_level(a, 1.0, ms(33));
        }
        for _ in 0..60 {
            b = smooth_level(b, 1.0, ms(16));
        }
        assert!(a > 0.99 && b > 0.99);
        // A single 60 Hz frame closes 28 %.
        assert!((smooth_level(0.0, 1.0, Duration::from_secs_f32(1.0 / 60.0)) - 0.28).abs() < 1e-3);
        // Close enough lands exactly, so the animation can stop.
        assert_eq!(smooth_level(0.998, 1.0, ms(16)), 1.0);
        assert_eq!(smooth_level(0.3, 0.3, ms(16)), 0.3);
    }

    #[test]
    fn a_long_sentence_scrolls_at_the_pace_of_speech() {
        // Nothing moves during the lead.
        assert_eq!(follow_progress(ms(600), 300), 0.0);
        // 300 characters take 20 s.
        let half = follow_progress(ms(700 + 10_000), 300);
        assert!((half - 0.5).abs() < 1e-3, "{half}");
        assert_eq!(follow_progress(ms(700 + 20_000), 300), 1.0);
        // A short one still takes at least 2.5 s; a huge one at most 90 s.
        assert!((follow_progress(ms(700 + 1250), 10) - 0.5).abs() < 1e-3);
        assert!(follow_progress(ms(700 + 89_000), 100_000) < 1.0);
        assert_eq!(follow_progress(ms(700 + 90_000), 100_000), 1.0);
    }
}
