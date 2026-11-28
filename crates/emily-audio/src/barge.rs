//! Barge-in: noticing that the user started talking while Emily is speaking.
//!
//! This only works on the echo-cancelled microphone (see [`crate::echo`]): on the plain one the
//! detector would hear Emily's own voice from the speakers. [`BargeInWatcher`] subscribes to the
//! hub and runs a [`BargeInDetector`] over its chunks; the detector is a pure state machine
//! driven by the chunk timestamps, so it is tested with synthetic frames.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::echo::EchoLink;
use crate::error::AudioError;
use crate::hub::{CHUNK_SAMPLES, MicChunk, MicHub, MicSubscription};
use crate::source::join_timeout;
use crate::vad::{
    EarshotClassifier, EndpointConfig, Endpointer, FRAME_MS, FRAME_SAMPLES, SpeechClassifier,
    speech_window,
};
use crate::voice::{Verdict, VoiceGate};

/// Smoothed speech needed before it counts as the user talking.
pub const BARGE_IN_SPEECH_MS: u32 = 350;
/// Ignored after playback starts: the echo canceller is still adapting.
pub const BARGE_IN_WARMUP: Duration = Duration::from_millis(300);
/// A pause in playback shorter than this (between two sentences) does not restart the warm-up.
const PLAYBACK_GAP: Duration = Duration::from_millis(400);
/// Gaps in speech bridged when counting it (shorter than the hub's wake hand-off uses).
const HANGOVER_MS: u32 = 100;
/// The recording starts this long before the detected speech began, so the first sound (which
/// the smoothing needs a moment to confirm) is in it.
const LEAD: Duration = Duration::from_millis(200);
/// How often the watcher thread checks for a stop request while no audio arrives.
const POLL: Duration = Duration::from_millis(100);
/// Timeout for joining the watcher thread.
const JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// With a voice gate: speech needed before the first judgement.
const FIRST_JUDGE_MS: u32 = 800;
/// With a voice gate: speech between judgements while it keeps being rejected.
const JUDGE_EVERY_MS: u32 = 500;
/// With a voice gate: the speech judged is the last this-many milliseconds.
const WINDOW_MS: u32 = 1500;
/// With a voice gate: this long without speech ends a stretch of speech.
const STRETCH_END_MS: u32 = 300;
/// Frames after a speech frame still counted as speech when judging (word gaps).
const HANG_FRAMES: usize = 4;
/// With a voice gate: the audio kept for judging (a little more than the window).
const HISTORY_FRAMES: usize = (WINDOW_MS / FRAME_MS) as usize + 32;

/// The user spoke over Emily.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BargeIn {
    /// Where the recording of their words should start (a little before the speech began).
    pub at: Instant,
    /// How much smoothed speech was heard before this fired.
    pub speech_ms: u32,
}

/// Decides, chunk by chunk, whether the user is talking over Emily. Time is taken from the
/// chunks, never from the clock.
pub(crate) struct BargeInDetector<C: SpeechClassifier> {
    classifier: C,
    endpoint: Endpointer,
    /// Samples not yet forming a whole VAD frame.
    pending: Vec<f32>,
    /// When the current stretch of playback began (`None` while nothing plays).
    speaking_since: Option<Instant>,
    /// When playback was last seen going on.
    last_speaking: Option<Instant>,
    /// Already fired for this stretch of playback.
    fired: bool,
    /// Tells the user's voice from other voices; `None` fires on any speech.
    voice: Option<VoiceGate>,
    /// With a voice gate: the latest frames (and the classifier's decision on each), for
    /// judging whose voice it is.
    hist: Vec<f32>,
    hist_raw: Vec<bool>,
    /// With a voice gate: speech was detected and is being judged.
    watching: bool,
    /// When the speech being judged began.
    began: Option<Instant>,
    /// Speech (ms) at which to judge next.
    next_judge_ms: u32,
    /// The speech has been judged at least once (and was another voice).
    judged: bool,
    /// Consecutive smoothed non-speech frames.
    quiet: u32,
    /// The "ignored another voice" line has been logged for this stretch.
    logged: bool,
}

impl<C: SpeechClassifier> BargeInDetector<C> {
    #[cfg(test)]
    pub(crate) fn new(classifier: C) -> Self {
        Self::with_voice(classifier, None)
    }

    pub(crate) fn with_voice(classifier: C, voice: Option<VoiceGate>) -> Self {
        Self {
            classifier,
            endpoint: Self::endpointer(),
            pending: Vec::with_capacity(FRAME_SAMPLES + CHUNK_SAMPLES),
            speaking_since: None,
            last_speaking: None,
            fired: false,
            voice,
            hist: Vec::new(),
            hist_raw: Vec::new(),
            watching: false,
            began: None,
            next_judge_ms: FIRST_JUDGE_MS,
            judged: false,
            quiet: 0,
            logged: false,
        }
    }

    fn endpointer() -> Endpointer {
        Endpointer::new(EndpointConfig {
            // Never ends: the detector is dropped back to idle by the playback stopping.
            end_silence_ms: u32::MAX / 2,
            min_speech_ms: BARGE_IN_SPEECH_MS,
            hangover_ms: HANGOVER_MS,
        })
    }

    fn reset(&mut self) {
        self.endpoint = Self::endpointer();
        self.pending.clear();
        self.hist.clear();
        self.hist_raw.clear();
        self.watching = false;
        self.began = None;
        self.next_judge_ms = FIRST_JUDGE_MS;
        self.judged = false;
        self.quiet = 0;
        self.logged = false;
    }

    /// Feed one chunk. `speaking` is whether Emily's speech is playing right now.
    pub(crate) fn feed(
        &mut self,
        samples: &[f32],
        end: Instant,
        speaking: bool,
    ) -> Option<BargeIn> {
        if !speaking {
            // A short gap between sentences keeps the stretch (and the warm-up) going.
            let gap_over = self
                .last_speaking
                .is_none_or(|t| end.saturating_duration_since(t) > PLAYBACK_GAP);
            if gap_over {
                self.speaking_since = None;
                self.fired = false;
                self.reset();
            }
            return None;
        }
        self.last_speaking = Some(end);
        let since = *self.speaking_since.get_or_insert(end);
        if self.fired {
            return None;
        }
        if end.saturating_duration_since(since) < BARGE_IN_WARMUP {
            self.reset();
            return None;
        }

        self.pending.extend_from_slice(samples);
        let mut start = 0;
        let mut found = None;
        while self.pending.len() - start >= FRAME_SAMPLES {
            let frame = &self.pending[start..start + FRAME_SAMPLES];
            let raw = self.classifier.is_speech(frame);
            if self.voice.is_some() {
                self.hist.extend_from_slice(frame);
                self.hist_raw.push(raw);
            }
            start += FRAME_SAMPLES;
            let (smoothed, event) = self.endpoint.push(raw);
            self.quiet = if smoothed { 0 } else { self.quiet + 1 };
            if event.is_some() && found.is_none() {
                found = Some(self.endpoint.speech_ms());
            }
        }
        self.pending.drain(..start);
        if self.voice.is_some() {
            return self.gated(found, end);
        }
        let speech_ms = found?;
        self.fired = true;
        let began = end
            .checked_sub(Duration::from_millis(u64::from(speech_ms)))
            .unwrap_or(end);
        Some(BargeIn {
            at: began.checked_sub(LEAD).unwrap_or(began),
            speech_ms,
        })
    }
}

impl<C: SpeechClassifier> BargeInDetector<C> {
    /// With a voice gate: the speech the detector would fire on is judged first. Speech of
    /// another voice does not fire, but it is judged again while it goes on, so the user
    /// talking over a video still gets through.
    fn gated(&mut self, found: Option<u32>, end: Instant) -> Option<BargeIn> {
        let gate = self.voice.clone()?;
        // Only the latest frames matter for judging.
        if self.hist_raw.len() > HISTORY_FRAMES {
            let drop = self.hist_raw.len() - HISTORY_FRAMES;
            self.hist_raw.drain(..drop);
            self.hist.drain(..drop * FRAME_SAMPLES);
        }
        if !self.watching {
            let ms = found?;
            self.watching = true;
            self.began = Some(
                end.checked_sub(Duration::from_millis(u64::from(ms)))
                    .unwrap_or(end),
            );
        }
        let ms = self.endpoint.speech_ms();
        if self.quiet * FRAME_MS >= STRETCH_END_MS {
            // The stretch is over. A short one (a "stop") was never judged: judge it now.
            let mut out = None;
            if !self.judged {
                let verdict = self.judge_window(&gate);
                if verdict.is_not_mine() {
                    self.note_rejected(verdict);
                } else {
                    out = Some(self.fire(end, ms));
                }
            }
            if out.is_none() {
                self.reset();
            }
            return out;
        }
        if ms >= self.next_judge_ms {
            self.next_judge_ms = ms + JUDGE_EVERY_MS;
            let verdict = self.judge_window(&gate);
            if verdict.is_not_mine() {
                self.judged = true;
                self.note_rejected(verdict);
            } else {
                return Some(self.fire(end, ms));
            }
        }
        None
    }

    fn judge_window(&self, gate: &VoiceGate) -> Verdict {
        let (audio, ms) = speech_window(
            &self.hist,
            &self.hist_raw,
            (WINDOW_MS / FRAME_MS) as usize,
            HANG_FRAMES,
        );
        gate.judge(&audio, ms)
    }

    fn note_rejected(&mut self, verdict: Verdict) {
        if !self.logged {
            self.logged = true;
            tracing::info!(score = ?verdict.score(), "ignored another voice over Emily");
        }
    }

    fn fire(&mut self, end: Instant, speech_ms: u32) -> BargeIn {
        self.fired = true;
        let began = self.began.unwrap_or(end);
        let floor = end
            .checked_sub(Duration::from_millis(u64::from(WINDOW_MS)) + LEAD)
            .unwrap_or(end);
        let at = began.checked_sub(LEAD).unwrap_or(began).max(floor);
        BargeIn { at, speech_ms }
    }
}

/// A background thread that watches the microphone for the user talking over Emily and calls
/// `on_barge_in` when they do. Stops when dropped.
pub struct BargeInWatcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl BargeInWatcher {
    /// Subscribe to `hub` (opening it if needed, on the voice-processing unit when the hub has
    /// been told to use it) and start watching. Detection only happens while `link` is active
    /// and speech is playing through it. With a `voice` gate, speech that is judged to be
    /// another voice (a video, the TV) does not count as the user talking over Emily.
    pub fn start(
        hub: &MicHub,
        link: EchoLink,
        voice: Option<VoiceGate>,
        on_barge_in: impl Fn(BargeIn) + Send + 'static,
    ) -> Result<BargeInWatcher, AudioError> {
        let sub = hub.subscribe()?;
        Self::start_with(sub, link, EarshotClassifier::new(), voice, on_barge_in)
    }

    fn start_with<C: SpeechClassifier + Send + 'static>(
        sub: MicSubscription,
        link: EchoLink,
        classifier: C,
        voice: Option<VoiceGate>,
        on_barge_in: impl Fn(BargeIn) + Send + 'static,
    ) -> Result<BargeInWatcher, AudioError> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("emily-barge-in".into())
            .spawn(move || watch(sub, link, classifier, voice, thread_stop, on_barge_in))
            .map_err(|e| AudioError::Thread(e.to_string()))?;
        Ok(BargeInWatcher {
            stop,
            thread: Some(thread),
        })
    }
}

fn watch<C: SpeechClassifier>(
    sub: MicSubscription,
    link: EchoLink,
    classifier: C,
    voice: Option<VoiceGate>,
    stop: Arc<AtomicBool>,
    on_barge_in: impl Fn(BargeIn),
) {
    let mut detector = BargeInDetector::with_voice(classifier, voice);
    while !stop.load(Ordering::Acquire) {
        let Some(MicChunk { samples, end }) = sub.recv_timeout(POLL) else {
            if sub.is_closed() {
                return;
            }
            continue;
        };
        let speaking = link.is_active() && link.is_playing();
        if let Some(found) = detector.feed(&samples, end, speaking) {
            on_barge_in(found);
        }
    }
}

impl Drop for BargeInWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            join_timeout(h, JOIN_TIMEOUT, "barge-in watcher");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Speech" is any frame whose first sample is non-zero.
    struct Marker;
    impl SpeechClassifier for Marker {
        fn is_speech(&mut self, frame: &[f32]) -> bool {
            frame[0] != 0.0
        }
    }

    use crate::voice::SpeakerScorer;

    /// Scores a clip by its loudness: loud (the "video", 0.5) is someone else, quiet (the
    /// "user", 0.2) is the user.
    struct ByLevel;
    impl SpeakerScorer for ByLevel {
        fn score(&self, samples: &[f32]) -> Option<f32> {
            let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            Some(if peak > 0.35 { 0.1 } else { 0.8 })
        }
    }

    const VIDEO: f32 = 0.5;
    const USER: f32 = 0.2;

    fn gated() -> BargeInDetector<Marker> {
        BargeInDetector::with_voice(Marker, Some(VoiceGate::new(std::sync::Arc::new(ByLevel))))
    }

    struct Clock {
        t0: Instant,
        samples: u64,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                t0: Instant::now(),
                samples: 0,
            }
        }

        /// Feed `ms` of audio (speech or silence) in 20 ms chunks.
        fn run(
            &mut self,
            d: &mut BargeInDetector<Marker>,
            ms: u32,
            speech: bool,
            speaking: bool,
        ) -> Option<BargeIn> {
            let mut fired = None;
            for _ in 0..ms / 20 {
                self.samples += CHUNK_SAMPLES as u64;
                let end = self.t0 + Duration::from_secs_f64(self.samples as f64 / 16_000.0);
                let chunk = vec![if speech { 0.5 } else { 0.0 }; CHUNK_SAMPLES];
                if let Some(b) = d.feed(&chunk, end, speaking) {
                    fired.get_or_insert(b);
                }
            }
            fired
        }
    }

    impl Clock {
        /// Like `run`, but the speech has a level (what the fake scorer keys on).
        fn run_level(
            &mut self,
            d: &mut BargeInDetector<Marker>,
            ms: u32,
            level: f32,
        ) -> Option<BargeIn> {
            let mut fired = None;
            for _ in 0..ms / 20 {
                self.samples += CHUNK_SAMPLES as u64;
                let end = self.t0 + Duration::from_secs_f64(self.samples as f64 / 16_000.0);
                let chunk = vec![level; CHUNK_SAMPLES];
                if let Some(b) = d.feed(&chunk, end, true) {
                    fired.get_or_insert(b);
                }
            }
            fired
        }
    }

    #[test]
    fn another_voice_never_fires() {
        let mut d = gated();
        let mut c = Clock::new();
        c.run(&mut d, 500, false, true);
        assert!(c.run_level(&mut d, 4000, VIDEO).is_none());
        // A pause, then the video again.
        c.run(&mut d, 600, false, true);
        assert!(c.run_level(&mut d, 3000, VIDEO).is_none());
    }

    #[test]
    fn fires_once_the_window_turns_into_the_user() {
        let mut d = gated();
        let mut c = Clock::new();
        c.run(&mut d, 500, false, true);
        assert!(c.run_level(&mut d, 2500, VIDEO).is_none());
        // The user talks over the video: the window fills with their voice.
        let b = c.run_level(&mut d, 3000, USER).expect("fires");
        assert!(b.speech_ms >= FIRST_JUDGE_MS);
        assert!(c.run_level(&mut d, 1000, USER).is_none(), "only once");
    }

    #[test]
    fn the_user_alone_fires_after_the_first_judgement() {
        let mut d = gated();
        let mut c = Clock::new();
        c.run(&mut d, 500, false, true);
        assert!(c.run_level(&mut d, 600, USER).is_none());
        let b = c.run_level(&mut d, 400, USER).expect("fires");
        assert!(b.speech_ms >= FIRST_JUDGE_MS);
    }

    #[test]
    fn a_short_word_is_judged_when_it_ends_and_fires() {
        let mut d = gated();
        let mut c = Clock::new();
        c.run(&mut d, 500, false, true);
        assert!(c.run_level(&mut d, 400, VIDEO).is_none());
        // Too short to score: unsure, so it counts.
        let b = c.run(&mut d, 600, false, true).expect("fires when it ends");
        assert!(b.speech_ms >= BARGE_IN_SPEECH_MS);
    }

    #[test]
    fn a_rejected_stretch_re_arms_for_the_next_one() {
        let mut d = gated();
        let mut c = Clock::new();
        c.run(&mut d, 500, false, true);
        assert!(c.run_level(&mut d, 2000, VIDEO).is_none());
        c.run(&mut d, 600, false, true);
        assert!(c.run_level(&mut d, 600, USER).is_none());
        assert!(c.run_level(&mut d, 600, USER).is_some());
    }

    #[test]
    fn without_a_gate_it_still_fires_at_350_ms() {
        let mut d = BargeInDetector::with_voice(Marker, None);
        let mut c = Clock::new();
        c.run(&mut d, 500, false, true);
        assert!(c.run_level(&mut d, 400, VIDEO).is_some());
    }

    #[test]
    fn fires_after_enough_speech_and_reports_when_it_began() {
        let mut d = BargeInDetector::new(Marker);
        let mut c = Clock::new();
        assert!(c.run(&mut d, 600, false, true).is_none());
        let started = c.t0 + Duration::from_secs_f64(c.samples as f64 / 16_000.0);
        let b = c.run(&mut d, 600, true, true).expect("fires");
        assert!(b.speech_ms >= BARGE_IN_SPEECH_MS && b.speech_ms < BARGE_IN_SPEECH_MS + 60);
        // The recording starts a little before the speech did, never after.
        assert!(b.at <= started);
        assert!(started - b.at < Duration::from_millis(400));
    }

    #[test]
    fn fires_only_once_per_stretch_of_playback() {
        let mut d = BargeInDetector::new(Marker);
        let mut c = Clock::new();
        c.run(&mut d, 400, false, true);
        assert!(c.run(&mut d, 600, true, true).is_some());
        assert!(c.run(&mut d, 600, true, true).is_none());
    }

    #[test]
    fn speech_during_the_warm_up_is_ignored() {
        let mut d = BargeInDetector::new(Marker);
        let mut c = Clock::new();
        // Speech from the very first moment of playback: the first 300 ms do not count, and
        // what is left after them is short of 350 ms.
        assert!(c.run(&mut d, 500, true, true).is_none());
        // Keeps going: now the full 350 ms has been heard after the warm-up.
        assert!(c.run(&mut d, 400, true, true).is_some());
    }

    #[test]
    fn short_blips_do_not_fire() {
        let mut d = BargeInDetector::new(Marker);
        let mut c = Clock::new();
        c.run(&mut d, 500, false, true);
        for _ in 0..5 {
            assert!(c.run(&mut d, 140, true, true).is_none());
            assert!(c.run(&mut d, 400, false, true).is_none());
        }
    }

    #[test]
    fn nothing_fires_while_emily_is_silent() {
        let mut d = BargeInDetector::new(Marker);
        let mut c = Clock::new();
        assert!(c.run(&mut d, 3000, true, false).is_none());
    }

    #[test]
    fn a_short_gap_in_playback_keeps_the_warm_up_done() {
        let mut d = BargeInDetector::new(Marker);
        let mut c = Clock::new();
        c.run(&mut d, 600, false, true);
        // Between two sentences.
        c.run(&mut d, 200, false, false);
        assert!(c.run(&mut d, 600, true, true).is_some());
    }

    #[test]
    fn a_long_pause_restarts_the_warm_up_and_re_arms() {
        let mut d = BargeInDetector::new(Marker);
        let mut c = Clock::new();
        c.run(&mut d, 400, false, true);
        assert!(c.run(&mut d, 600, true, true).is_some());
        c.run(&mut d, 1000, false, false);
        // Playback starts again with the user already talking: warm-up first.
        assert!(c.run(&mut d, 300, true, true).is_none());
        assert!(c.run(&mut d, 600, true, true).is_some());
    }
}
