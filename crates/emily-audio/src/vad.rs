//! Voice-activity detection and utterance endpointing.
//!
//! The endpointing logic ([`Endpointer`]) is a pure state machine fed one boolean per VAD
//! frame, so it can be tested without audio hardware or a model.

use std::ops::Range;

/// Samples per VAD frame (16 ms at 16 kHz); the frame size earshot requires.
pub(crate) const FRAME_SAMPLES: usize = 256;
/// Duration of one VAD frame in milliseconds.
pub(crate) const FRAME_MS: u32 = 16;

/// Tuning for [`Endpointer`]. All durations are in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointConfig {
    /// Non-speech after speech that ends the utterance.
    pub end_silence_ms: u32,
    /// Smoothed speech needed (consecutively) before speech is considered started.
    pub min_speech_ms: u32,
    /// After a speech frame, keep reporting speech for this long (bridges short gaps).
    pub hangover_ms: u32,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self {
            end_silence_ms: 800,
            min_speech_ms: 100,
            hangover_ms: 150,
        }
    }
}

/// An endpointing transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointEvent {
    /// Speech began (reported once).
    SpeechStarted,
    /// Enough non-speech followed speech (reported once).
    SpeechEnded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Speaking,
    Ended,
}

/// Frame-level endpointing state machine with hangover smoothing.
#[derive(Debug, Clone)]
pub struct Endpointer {
    state: State,
    hangover_frames: u32,
    start_frames: u32,
    end_frames: u32,
    hang_left: u32,
    run: u32,
    silence_run: u32,
    speech_frames: u32,
}

fn to_frames(ms: u32) -> u32 {
    ms.div_ceil(FRAME_MS)
}

impl Endpointer {
    /// Create an endpointer in its initial (no speech yet) state.
    pub fn new(cfg: EndpointConfig) -> Self {
        Self {
            state: State::Idle,
            hangover_frames: to_frames(cfg.hangover_ms),
            start_frames: to_frames(cfg.min_speech_ms).max(1),
            end_frames: to_frames(cfg.end_silence_ms).max(1),
            hang_left: 0,
            run: 0,
            silence_run: 0,
            speech_frames: 0,
        }
    }

    /// Feed one frame's raw speech decision. Returns the smoothed (hangover-extended)
    /// decision for that frame and an event if a transition happened.
    pub fn push(&mut self, raw_speech: bool) -> (bool, Option<EndpointEvent>) {
        let smoothed = if raw_speech {
            self.hang_left = self.hangover_frames;
            true
        } else if self.hang_left > 0 {
            self.hang_left -= 1;
            true
        } else {
            false
        };

        let event = match self.state {
            State::Idle => {
                if smoothed {
                    self.run += 1;
                    if self.run >= self.start_frames {
                        self.state = State::Speaking;
                        self.speech_frames = self.run;
                        self.silence_run = 0;
                        Some(EndpointEvent::SpeechStarted)
                    } else {
                        None
                    }
                } else {
                    self.run = 0;
                    None
                }
            }
            State::Speaking => {
                if smoothed {
                    self.speech_frames += 1;
                    self.silence_run = 0;
                    None
                } else {
                    self.silence_run += 1;
                    if self.silence_run >= self.end_frames {
                        self.state = State::Ended;
                        Some(EndpointEvent::SpeechEnded)
                    } else {
                        None
                    }
                }
            }
            State::Ended => None,
        };
        (smoothed, event)
    }

    /// Forget the hangover of the speech just seen: the next non-speech frame counts as such.
    pub(crate) fn clear_hangover(&mut self) {
        self.hang_left = 0;
    }

    /// True while an utterance is in progress: speech has started and not yet ended.
    pub fn is_speaking(&self) -> bool {
        self.state == State::Speaking
    }

    /// Change how much non-speech ends the utterance. Takes effect from the next frame.
    pub fn set_end_silence_ms(&mut self, ms: u32) {
        self.end_frames = to_frames(ms).max(1);
    }

    /// True once speech has started (even if it has since ended).
    pub fn has_speech(&self) -> bool {
        self.state != State::Idle
    }

    /// Milliseconds of (smoothed) speech seen since it started.
    pub fn speech_ms(&self) -> u32 {
        self.speech_frames * FRAME_MS
    }
}

/// Given per-frame speech flags, return the sample range to keep: from `pad` samples before
/// the first speech frame to `pad` after the last, clamped to `len`. `None` if no frame is speech.
pub fn trim_to_speech(
    len: usize,
    flags: &[bool],
    frame_len: usize,
    pad: usize,
) -> Option<Range<usize>> {
    let first = flags.iter().position(|&f| f)?;
    let last = flags.iter().rposition(|&f| f)?;
    let start = (first * frame_len).saturating_sub(pad);
    let end = ((last + 1) * frame_len + pad).min(len);
    Some(start..end)
}

/// The speech in the last `window_frames` frames, for judging whose voice it is: the frames
/// flagged in `raw` (plus `hang` frames after each, so word gaps do not chop it) joined up.
/// `samples` and `raw` start at the same frame (frame `i` is `samples[i * FRAME_SAMPLES..]`).
/// Returns the audio and its length in milliseconds.
pub(crate) fn speech_window(
    samples: &[f32],
    raw: &[bool],
    window_frames: usize,
    hang: usize,
) -> (Vec<f32>, u32) {
    let n = raw.len().min(samples.len() / FRAME_SAMPLES);
    let start = n.saturating_sub(window_frames);
    let mut out = Vec::new();
    let mut left = 0usize;
    // Hang-over needs to see speech just before the window too.
    for i in start.saturating_sub(hang)..n {
        if raw[i] {
            left = hang + 1;
        }
        if left > 0 {
            left -= 1;
            if i >= start {
                out.extend_from_slice(&samples[i * FRAME_SAMPLES..(i + 1) * FRAME_SAMPLES]);
            }
        }
    }
    let ms = (out.len() / FRAME_SAMPLES) as u32 * FRAME_MS;
    (out, ms)
}

/// Classifies one 256-sample, 16 kHz frame as speech or not.
pub(crate) trait SpeechClassifier {
    /// `frame` is exactly [`FRAME_SAMPLES`] long.
    fn is_speech(&mut self, frame: &[f32]) -> bool;
}

/// earshot-backed classifier.
pub(crate) struct EarshotClassifier {
    detector: Box<earshot::Detector>,
    threshold: f32,
}

impl EarshotClassifier {
    pub(crate) fn new() -> Self {
        Self {
            detector: earshot::Detector::default_boxed(),
            threshold: 0.5,
        }
    }
}

impl SpeechClassifier for EarshotClassifier {
    fn is_speech(&mut self, frame: &[f32]) -> bool {
        self.detector.predict_f32(frame) >= self.threshold
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> EndpointConfig {
        // 3 frames to start, 5 frames of silence to end, 2 frames hangover.
        EndpointConfig {
            end_silence_ms: 5 * FRAME_MS,
            min_speech_ms: 3 * FRAME_MS,
            hangover_ms: 2 * FRAME_MS,
        }
    }

    fn run(ep: &mut Endpointer, pattern: &[bool]) -> Vec<(usize, EndpointEvent)> {
        pattern
            .iter()
            .enumerate()
            .filter_map(|(i, &b)| ep.push(b).1.map(|e| (i, e)))
            .collect()
    }

    #[test]
    fn silence_never_triggers() {
        let mut ep = Endpointer::new(cfg());
        assert!(run(&mut ep, &[false; 100]).is_empty());
        assert!(!ep.has_speech());
    }

    #[test]
    fn short_blip_below_min_speech_is_ignored() {
        let mut ep = Endpointer::new(EndpointConfig {
            hangover_ms: 0,
            ..cfg()
        });
        let mut p = vec![false; 5];
        p.push(true);
        p.extend([false; 30]);
        assert!(run(&mut ep, &p).is_empty());
        assert!(!ep.has_speech());
    }

    #[test]
    fn start_then_end_once() {
        let mut ep = Endpointer::new(cfg());
        let mut p = vec![false; 4];
        p.extend([true; 10]);
        p.extend([false; 40]);
        let ev = run(&mut ep, &p);
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0], (6, EndpointEvent::SpeechStarted)); // 3rd consecutive speech frame
        // last speech at index 13; 2 hangover frames; then 5 silent frames → index 13+2+5 = 20
        assert_eq!(ev[1], (20, EndpointEvent::SpeechEnded));
        assert!(ep.has_speech());
    }

    #[test]
    fn hangover_bridges_short_gaps() {
        let mut ep = Endpointer::new(cfg());
        let mut p = vec![true; 5];
        p.extend([false; 3]); // 2 covered by hangover, 1 silent frame (< end threshold)
        p.extend([true; 5]);
        p.extend([false; 30]);
        let ev = run(&mut ep, &p);
        let ends: Vec<_> = ev
            .iter()
            .filter(|(_, e)| *e == EndpointEvent::SpeechEnded)
            .collect();
        assert_eq!(ends.len(), 1);
        assert!(ends[0].0 > 12, "ended mid-utterance at {}", ends[0].0);
    }

    #[test]
    fn smoothed_flags_extend_by_hangover() {
        let mut ep = Endpointer::new(cfg());
        let flags: Vec<bool> = [true, false, false, false, false]
            .iter()
            .map(|&b| ep.push(b).0)
            .collect();
        assert_eq!(flags, vec![true, true, true, false, false]);
    }

    #[test]
    fn speech_ms_counts_smoothed_frames() {
        let mut ep = Endpointer::new(EndpointConfig {
            hangover_ms: 0,
            ..cfg()
        });
        run(&mut ep, &[true; 10]);
        assert_eq!(ep.speech_ms(), 10 * FRAME_MS);
    }

    #[test]
    fn no_events_after_end() {
        let mut ep = Endpointer::new(cfg());
        let mut p = vec![true; 5];
        p.extend([false; 20]);
        p.extend([true; 10]);
        let ev = run(&mut ep, &p);
        assert_eq!(ev.len(), 2);
    }

    #[test]
    fn trim_keeps_padding() {
        let mut flags = vec![false; 100];
        flags[40..50].fill(true);
        // frame 256: speech spans samples 10240..12800; pad 3200
        let r = trim_to_speech(100 * 256, &flags, 256, 3200).unwrap();
        assert_eq!(r, 10240 - 3200..12800 + 3200);
    }

    #[test]
    fn trim_clamps_to_bounds() {
        let mut flags = vec![false; 10];
        flags[0] = true;
        flags[9] = true;
        let r = trim_to_speech(2500, &flags, 256, 3200).unwrap();
        assert_eq!(r, 0..2500);
    }

    #[test]
    fn trim_none_without_speech() {
        assert!(trim_to_speech(1000, &[false; 3], 256, 100).is_none());
        assert!(trim_to_speech(0, &[], 256, 100).is_none());
    }
}
