//! Everything about the overlay that changes with time, as one pure value.
//!
//! [`Animation`] is told what happened (a new frame from the model, a microphone level, a pulse,
//! the pointer arriving) and is asked what the picture looks like at a given time ([`Look`]) and
//! whether it will look different a moment later ([`Animation::is_moving`]). The window draws a
//! new picture only while the answer is yes, so a still overlay costs nothing.

use std::time::{Duration, Instant};

use super::card_view::has_content;
use super::motion::{EASE, SETTLE, Tween, follow_progress};
use super::orb::{OrbAnim, OrbLook};
use super::protocol::Frame;

/// How often a moving picture is redrawn (about 30 times a second).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// The window fades in or out over this long, and slides over [`HUD_SLIDE`].
const HUD_FADE: Duration = Duration::from_millis(320);
const HUD_SLIDE: Duration = Duration::from_millis(420);
/// The window starts this far above its place and sinks into it.
pub const HUD_RISE: f32 = 8.0;
/// The card fades over this long, and slides over [`CARD_SLIDE`].
const CARD_FADE: Duration = Duration::from_millis(250);
const CARD_SLIDE: Duration = Duration::from_millis(350);
/// The card starts this far to the left of its place.
pub const CARD_SHIFT: f32 = 6.0;
/// A new line of text fades in over this long, rising from [`TEXT_RISE`] below its place.
const TEXT_SWAP: Duration = Duration::from_millis(300);
pub const TEXT_RISE: f32 = 3.0;
/// Reduced motion shortens every fade to nothing much.
const CALM: Duration = Duration::from_millis(10);

/// The picture at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Look {
    /// How visible the whole overlay is, 0..1.
    pub alpha: f32,
    /// How far above its place the whole overlay is, in points.
    pub rise: f32,
    /// How visible the card is, 0..1.
    pub card_alpha: f32,
    /// How far left of its place the card is, in points.
    pub card_shift: f32,
    /// How visible the main line is (a new line fades in), 0..1.
    pub text_alpha: f32,
    /// How far below its place the main line is, in points.
    pub text_rise: f32,
    /// How far the sentence has scrolled, 0..1 (only a sentence taller than its box scrolls).
    pub scroll: f32,
    /// The orb.
    pub orb: OrbLook,
}

/// The overlay's motion.
#[derive(Debug, Clone)]
pub struct Animation {
    orb: OrbAnim,
    alpha: Tween,
    rise: Tween,
    card_alpha: Tween,
    card_shift: Tween,
    text_swap: Tween,
    text: String,
    text_chars: usize,
    text_since: Instant,
    calm: bool,
}

impl Animation {
    /// A hidden overlay. `calm` is the system's reduced-motion setting.
    pub fn new(now: Instant, calm: bool) -> Self {
        Self {
            orb: OrbAnim::new(now, calm),
            alpha: Tween::at_rest(0.0, now),
            rise: Tween::at_rest(0.0, now),
            card_alpha: Tween::at_rest(0.0, now),
            card_shift: Tween::at_rest(0.0, now),
            text_swap: Tween::at_rest(1.0, now),
            text: String::new(),
            text_chars: 0,
            text_since: now,
            calm,
        }
    }

    /// Follow the reduced-motion setting.
    pub fn set_calm(&mut self, calm: bool) {
        self.calm = calm;
        self.orb.set_calm(calm);
    }

    fn fade(&self, d: Duration) -> Duration {
        if self.calm { CALM } else { d }
    }

    /// The model's frame changed.
    pub fn apply(&mut self, frame: &Frame, now: Instant) {
        self.orb.set_mode(frame.orb, now);
        let shown = if frame.visible { 1.0 } else { 0.0 };
        self.alpha.retarget(shown, now, self.fade(HUD_FADE), EASE);
        self.rise.retarget(shown, now, self.fade(HUD_SLIDE), SETTLE);
        let carded = if has_content(frame) { 1.0 } else { 0.0 };
        self.card_alpha
            .retarget(carded, now, self.fade(CARD_FADE), EASE);
        self.card_shift
            .retarget(carded, now, self.fade(CARD_SLIDE), SETTLE);
        if frame.text != self.text {
            self.text.clone_from(&frame.text);
            self.text_chars = self.text.chars().count();
            self.text_since = now;
            self.text_swap.set(0.0, now);
            self.text_swap.retarget(1.0, now, TEXT_SWAP, EASE);
        }
    }

    /// The microphone level.
    pub fn set_level(&mut self, level: f32, now: Instant) {
        self.orb.set_level(level, now);
    }

    /// The wake word was heard.
    pub fn pulse(&mut self, now: Instant) {
        self.orb.pulse(now);
    }

    /// The pointer arrived over the orb, or left it.
    pub fn set_hover(&mut self, over: bool, now: Instant) {
        self.orb.set_hover(over, now);
    }

    /// Move the smoothed values on to `now`. Call before [`Animation::look`].
    pub fn step(&mut self, now: Instant) {
        self.orb.step(now);
    }

    fn scroll(&self, now: Instant) -> f32 {
        follow_progress(
            now.saturating_duration_since(self.text_since),
            self.text_chars,
        )
    }

    /// The picture at `now`. `overflows` says that the sentence is taller than its box.
    pub fn look(&self, now: Instant, overflows: bool) -> Look {
        let rest = |t: &Tween| t.value(now);
        Look {
            alpha: rest(&self.alpha),
            rise: HUD_RISE * (1.0 - rest(&self.rise)),
            card_alpha: rest(&self.card_alpha),
            card_shift: CARD_SHIFT * (1.0 - rest(&self.card_shift)),
            text_alpha: rest(&self.text_swap),
            text_rise: TEXT_RISE * (1.0 - rest(&self.text_swap)),
            scroll: if overflows { self.scroll(now) } else { 0.0 },
            orb: self.orb.look(now),
        }
    }

    /// Will the picture look different a moment after `now`? False for an overlay that is not
    /// on screen, however busy its orb would be.
    pub fn is_moving(&self, now: Instant, overflows: bool) -> bool {
        let on_screen = self.alpha.is_running(now) || self.alpha.value(now) > 0.0;
        on_screen
            && ([
                &self.alpha,
                &self.rise,
                &self.card_alpha,
                &self.card_shift,
                &self.text_swap,
            ]
            .iter()
            .any(|t| t.is_running(now))
                || self.orb.is_moving(now)
                || (overflows && self.scroll(now) < 1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::protocol::{Orb, TextKind};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn listening() -> Frame {
        Frame {
            orb: Orb::Listening,
            visible: true,
            active: true,
            text: "Listening\u{2026}".into(),
            kind: TextKind::Status,
            ..Frame::hidden()
        }
    }

    #[test]
    fn a_new_overlay_is_invisible_and_still() {
        let t0 = Instant::now();
        let a = Animation::new(t0, false);
        let look = a.look(t0, false);
        assert_eq!((look.alpha, look.card_alpha), (0.0, 0.0));
        assert!(!a.is_moving(t0, false));
        assert!(!a.is_moving(t0 + Duration::from_secs(60), true));
    }

    #[test]
    fn a_conversation_fades_the_overlay_in_and_sinks_it_into_place() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, false);
        a.apply(&listening(), t0);
        let start = a.look(t0, false);
        assert_eq!(start.alpha, 0.0);
        assert!((start.rise - HUD_RISE).abs() < 1e-4);
        assert!(a.is_moving(t0 + ms(10), false));
        let end = a.look(t0 + ms(500), false);
        assert_eq!(end.alpha, 1.0);
        assert_eq!(end.rise, 0.0);
        assert_eq!(end.card_alpha, 1.0, "the status text is shown in the card");
        assert_eq!(end.card_shift, 0.0);
        assert_eq!(end.text_alpha, 1.0);
    }

    #[test]
    fn standing_by_fades_it_out_and_then_it_is_still_again() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, false);
        a.apply(&listening(), t0);
        let t1 = t0 + Duration::from_secs(2);
        let mut f = listening();
        f.visible = false;
        f.orb = Orb::Idle;
        a.apply(&f, t1);
        assert!(a.look(t1 + ms(100), false).alpha < 1.0);
        let done = t1 + ms(500);
        assert_eq!(a.look(done, false).alpha, 0.0);
        // Nothing is on screen: a dim orb that "cycles" costs no frames.
        assert!(!a.is_moving(done, false));
    }

    #[test]
    fn an_orb_that_moves_by_itself_keeps_the_frames_coming_only_while_it_is_shown() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, false);
        let mut f = listening();
        f.orb = Orb::Speaking;
        a.apply(&f, t0);
        assert!(a.is_moving(t0 + Duration::from_secs(30), false));
        f.visible = false;
        a.apply(&f, t0 + Duration::from_secs(30));
        assert!(!a.is_moving(t0 + Duration::from_secs(31), false));
    }

    #[test]
    fn a_still_listening_overlay_is_still() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, false);
        a.apply(&listening(), t0);
        let later = t0 + Duration::from_secs(2);
        a.step(later);
        assert!(!a.is_moving(later, false));
        // A level makes it move until it has caught up.
        a.set_level(0.6, later);
        a.step(later + ms(33));
        assert!(a.is_moving(later + ms(33), false));
    }

    #[test]
    fn new_text_fades_in_and_the_same_text_does_not_restart_it() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, false);
        let mut f = listening();
        a.apply(&f, t0);
        assert_eq!(a.look(t0, false).text_alpha, 0.0);
        let mid = a.look(t0 + ms(100), false);
        assert!(mid.text_alpha > 0.0 && mid.text_alpha < 1.0);
        assert!(mid.text_rise > 0.0 && mid.text_rise < TEXT_RISE);
        a.apply(&f, t0 + ms(100));
        assert_eq!(a.look(t0 + ms(100), false).text_alpha, mid.text_alpha);
        f.text = "Thinking\u{2026}".into();
        a.apply(&f, t0 + ms(1000));
        assert_eq!(a.look(t0 + ms(1000), false).text_alpha, 0.0);
    }

    #[test]
    fn a_card_slides_in_with_the_first_words_and_out_without_them() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, false);
        let mut f = listening();
        f.text.clear();
        a.apply(&f, t0);
        assert_eq!(a.look(t0 + ms(600), false).card_alpha, 0.0);
        f.text = "Hello".into();
        a.apply(&f, t0 + ms(600));
        let l = a.look(t0 + ms(700), false);
        assert!(l.card_alpha > 0.0 && l.card_alpha < 1.0);
        assert!(l.card_shift > 0.0 && l.card_shift < CARD_SHIFT);
        assert_eq!(a.look(t0 + ms(1200), false).card_shift, 0.0);
    }

    #[test]
    fn a_long_sentence_scrolls_only_when_it_does_not_fit() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, false);
        let mut f = listening();
        f.orb = Orb::Listening;
        f.text = "x".repeat(300);
        f.kind = TextKind::Reply;
        a.apply(&f, t0);
        let later = t0 + Duration::from_secs(10);
        assert_eq!(a.look(later, false).scroll, 0.0, "it fits: nothing moves");
        assert!(a.look(later, true).scroll > 0.3);
        // Once it has scrolled all the way, nothing more is needed.
        let end = t0 + Duration::from_secs(25);
        assert_eq!(a.look(end, true).scroll, 1.0);
        a.step(end);
        assert!(!a.is_moving(end, true));
        assert!(a.is_moving(later, true));
    }

    #[test]
    fn reduced_motion_makes_fades_quick_and_the_orb_still() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, true);
        let mut f = listening();
        f.orb = Orb::Thinking;
        a.apply(&f, t0);
        assert_eq!(a.look(t0 + ms(20), false).alpha, 1.0);
        let later = t0 + Duration::from_secs(2);
        a.step(later);
        assert!(!a.is_moving(later, false));
        a.set_calm(false);
        assert!(a.is_moving(later, false));
    }

    #[test]
    fn the_pointer_makes_the_orb_swell_only_while_it_is_shown() {
        let t0 = Instant::now();
        let mut a = Animation::new(t0, false);
        a.apply(&listening(), t0);
        let t1 = t0 + Duration::from_secs(2);
        a.step(t1);
        a.set_hover(true, t1);
        assert!(a.is_moving(t1 + ms(10), false));
        assert!(a.look(t1 + ms(300), false).orb.scale > 1.05);
    }
}
