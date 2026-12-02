//! Barge-in: noticing that the user started talking while Emily is speaking.
//!
//! This works on the echo-cancelled microphone (see [`crate::echo`]): on the plain one the
//! detector would hear Emily's own voice from the speakers. The one exception is a headset
//! ([`BargeInWatcher::start_headset`]): its microphone sits next to the mouth and hears
//! almost nothing of the earphones, so the plain stream is used with a stricter threshold. [`BargeInWatcher`] subscribes to the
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
pub(crate) const POLL: Duration = Duration::from_millis(100);
/// Timeout for joining the watcher thread.
pub(crate) const JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// How far back the playback level looks (acoustic delay, the room's tail, the canceller's
/// lag): the loudest the speakers were over this long is what an echo can still be made of.
pub const PLAYBACK_WINDOW: Duration = Duration::from_millis(300);
/// Headset mode: the mic must be louder than this (RMS, about -34 dBFS) to count. A headset
/// microphone is close to the mouth, so a real voice is far above it, while the faint leak of
/// the earphones and room noise stay below. Four times the echo-unit floor, because there is
/// no echo canceller to lean on.
pub const HEADSET_FLOOR: f32 = 0.02;
/// Headset mode: smoothed speech needed before it counts. Longer than with the echo unit, so a
/// cough or a click on the cable does not cut Emily off.
pub const HEADSET_SPEECH_MS: u32 = 500;
/// The mic must be quieter than this to never count as the user, whatever the playback does
/// (RMS, full scale 1.0; about -46 dBFS). Speech quieter than this is not worth interrupting for.
const ABS_FLOOR: f32 = 0.005;
/// How much louder than the echo the user must be: 3 times in level, about +10 dB.
const MARGIN: f32 = 3.0;
/// The echo coupling (mic level over playback level) assumed before it is learned. High on
/// purpose: until the room has been heard, only a loud voice may interrupt. Real residual
/// echoes after the canceller are a fraction of this.
const INITIAL_COUPLING: f32 = 0.3;
/// The coupling is kept within these.
const MIN_COUPLING: f32 = 0.02;
/// An echo louder than half the playback is not an echo a canceller leaves behind; a ratio like
/// that is the user (or a failed canceller), so it is neither learned nor allowed to raise the
/// bar beyond 1.5 times the playback level.
const MAX_COUPLING: f32 = 0.5;
/// Playback quieter than this (RMS) teaches nothing and has no echo worth discounting.
const MIN_PLAYBACK_RMS: f32 = 0.005;
/// Learning steps: the estimate follows a louder echo quickly and a quieter one slowly, so it
/// settles near the upper range of what echo does (an expectile of about the 85th percentile).
const LEARN_UP: f32 = 0.1;
const LEARN_DOWN: f32 = 0.02;
/// The first this-many samples move the estimate down fast, to leave the cautious start.
const LEARN_FAST_SAMPLES: u32 = 20;
const LEARN_DOWN_FAST: f32 = 0.15;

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
    /// How long into a stretch of playback nothing counts yet.
    warmup: Duration,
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
    /// How loud the microphone is compared with what is being played (an echo's coupling),
    /// learned while Emily speaks and kept for the whole conversation.
    coupling: f32,
    /// Samples the coupling has learned from.
    learned: u32,
    /// Smoothed-speech milliseconds of this stretch of playback that were too quiet to be the
    /// user (judged to be Emily's echo), and the loudest of them.
    echo_ms: u32,
    echo_peak_mic: f32,
    echo_playback: f32,
    echo_logged: bool,
    /// Sum of the mic levels of the frames counted as the user, and how many.
    user_sum: f32,
    user_frames: u32,
    /// The latest playback level seen (for the logs).
    last_playback: f32,
    /// The level below which nothing counts as the user ([`ABS_FLOOR`], or the stricter
    /// [`HEADSET_FLOOR`]).
    floor: f32,
    /// Smoothed speech needed to fire ([`BARGE_IN_SPEECH_MS`], or [`HEADSET_SPEECH_MS`]).
    min_speech_ms: u32,
}

impl<C: SpeechClassifier> BargeInDetector<C> {
    #[cfg(test)]
    pub(crate) fn new(classifier: C) -> Self {
        Self::with_voice(classifier, None)
    }

    pub(crate) fn with_voice(classifier: C, voice: Option<VoiceGate>) -> Self {
        Self {
            classifier,
            endpoint: Self::endpointer(BARGE_IN_SPEECH_MS),
            pending: Vec::with_capacity(FRAME_SAMPLES + CHUNK_SAMPLES),
            speaking_since: None,
            last_speaking: None,
            warmup: BARGE_IN_WARMUP,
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
            coupling: INITIAL_COUPLING,
            learned: 0,
            echo_ms: 0,
            echo_peak_mic: 0.0,
            echo_playback: 0.0,
            echo_logged: false,
            user_sum: 0.0,
            user_frames: 0,
            last_playback: 0.0,
            floor: ABS_FLOOR,
            min_speech_ms: BARGE_IN_SPEECH_MS,
        }
    }

    /// For a headset on the plain stream (no echo canceller): a higher level floor and more
    /// speech needed than with the echo unit.
    pub(crate) fn headset(mut self) -> Self {
        self.floor = HEADSET_FLOOR;
        self.min_speech_ms = HEADSET_SPEECH_MS;
        // No echo canceller is adapting, so there is nothing to wait out.
        self.warmup = Duration::ZERO;
        self.endpoint = Self::endpointer(self.min_speech_ms);
        self
    }

    /// For listening while nothing plays (see [`crate::resume`]): there is no echo to adapt to,
    /// so speech counts from the first chunk.
    pub(crate) fn without_warmup(mut self) -> Self {
        self.warmup = Duration::ZERO;
        self
    }

    fn endpointer(min_speech_ms: u32) -> Endpointer {
        Endpointer::new(EndpointConfig {
            // Never ends: the detector is dropped back to idle by the playback stopping.
            end_silence_ms: u32::MAX / 2,
            min_speech_ms,
            hangover_ms: HANGOVER_MS,
        })
    }

    fn reset(&mut self) {
        self.endpoint = Self::endpointer(self.min_speech_ms);
        self.pending.clear();
        self.hist.clear();
        self.hist_raw.clear();
        self.watching = false;
        self.began = None;
        self.next_judge_ms = FIRST_JUDGE_MS;
        self.judged = false;
        self.quiet = 0;
        self.logged = false;
        self.user_sum = 0.0;
        self.user_frames = 0;
    }

    /// The level the microphone must exceed, per frame, for speech to count as the user: the
    /// echo Emily's playback can have made, with a margin. Without playback, only the floor.
    fn threshold(&self, playback_rms: f32) -> f32 {
        if playback_rms < MIN_PLAYBACK_RMS {
            self.floor
        } else {
            self.floor.max(MARGIN * self.coupling * playback_rms)
        }
    }

    /// Learn the coupling from one measurement (mic level over playback level).
    fn learn(&mut self, mic_rms: f32, playback_rms: f32) {
        if playback_rms < MIN_PLAYBACK_RMS || !mic_rms.is_finite() {
            return;
        }
        let ratio = mic_rms / playback_rms;
        if ratio > MAX_COUPLING {
            return;
        }
        let ratio = ratio.max(MIN_COUPLING);
        let down = if self.learned < LEARN_FAST_SAMPLES {
            LEARN_DOWN_FAST
        } else {
            LEARN_DOWN
        };
        let rate = if ratio > self.coupling {
            LEARN_UP
        } else {
            down
        };
        self.coupling =
            (self.coupling + rate * (ratio - self.coupling)).clamp(MIN_COUPLING, MAX_COUPLING);
        self.learned = self.learned.saturating_add(1);
    }

    fn log_fired(&self, speech_ms: u32) {
        let mic = if self.user_frames > 0 {
            self.user_sum / self.user_frames as f32
        } else {
            0.0
        };
        tracing::info!(
            speech_ms,
            mic_rms = r4(mic),
            playback_rms = r4(self.last_playback),
            coupling = r4(self.coupling),
            threshold = r4(self.threshold(self.last_playback)),
            "barge-in levels"
        );
    }

    fn log_echo_rejected(&mut self) {
        if self.echo_logged || self.echo_ms < self.min_speech_ms {
            return;
        }
        self.echo_logged = true;
        tracing::info!(
            speech_ms = self.echo_ms,
            mic_rms = r4(self.echo_peak_mic),
            playback_rms = r4(self.echo_playback),
            coupling = r4(self.coupling),
            threshold = r4(self.threshold(self.echo_playback)),
            "barge-in ignored: sounded like Emily's own voice"
        );
    }

    /// Feed one chunk. `speaking` is whether Emily's speech is playing right now;
    /// `playback_rms` is the loudest her playback was over the last [`PLAYBACK_WINDOW`] (RMS).
    pub(crate) fn feed(
        &mut self,
        samples: &[f32],
        end: Instant,
        speaking: bool,
        playback_rms: f32,
    ) -> Option<BargeIn> {
        if !speaking {
            // A short gap between sentences keeps the stretch (and the warm-up) going.
            let gap_over = self
                .last_speaking
                .is_none_or(|t| end.saturating_duration_since(t) > PLAYBACK_GAP);
            if gap_over {
                self.speaking_since = None;
                self.fired = false;
                self.echo_ms = 0;
                self.echo_peak_mic = 0.0;
                self.echo_logged = false;
                self.reset();
            }
            return None;
        }
        self.last_speaking = Some(end);
        self.last_playback = playback_rms;
        let since = *self.speaking_since.get_or_insert(end);
        if self.fired {
            return None;
        }
        if end.saturating_duration_since(since) < self.warmup {
            // Nothing counts yet, but the echo is already there to be measured: whatever the
            // microphone hears now is (nearly always) Emily.
            self.learn(rms(samples), playback_rms);
            self.reset();
            return None;
        }

        self.pending.extend_from_slice(samples);
        // Taken out so that the frames can be read while the rest of `self` is updated.
        let mut pending = std::mem::take(&mut self.pending);
        let mut start = 0;
        let mut found = None;
        while pending.len() - start >= FRAME_SAMPLES {
            let frame = &pending[start..start + FRAME_SAMPLES];
            let speech = self.classifier.is_speech(frame);
            let level = rms(frame);
            // Speech only counts as the user when it is louder than Emily's echo could be.
            let raw = speech && level > self.threshold(playback_rms);
            if speech {
                if raw {
                    self.user_sum += level;
                    self.user_frames += 1;
                } else {
                    self.echo_ms += FRAME_MS;
                    self.echo_peak_mic = self.echo_peak_mic.max(level);
                    self.echo_playback = self.echo_playback.max(playback_rms);
                    self.learn(level, playback_rms);
                }
            }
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
        pending.drain(..start);
        self.pending = pending;
        self.log_echo_rejected();
        if self.voice.is_some() {
            return self.gated(found, end);
        }
        let speech_ms = found?;
        self.fired = true;
        self.log_fired(speech_ms);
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
        self.log_fired(speech_ms);
        let began = self.began.unwrap_or(end);
        let floor = end
            .checked_sub(Duration::from_millis(u64::from(WINDOW_MS)) + LEAD)
            .unwrap_or(end);
        let at = began.checked_sub(LEAD).unwrap_or(began).max(floor);
        BargeIn { at, speech_ms }
    }
}

/// Root mean square of `samples` (zero for none).
fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// A level rounded for the logs.
fn r4(x: f32) -> f32 {
    (x * 10_000.0).round() / 10_000.0
}

/// A named background thread that is asked to stop (and joined) when dropped. The body polls
/// the flag it is given.
pub(crate) struct WatcherThread {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    name: &'static str,
}

impl WatcherThread {
    pub(crate) fn spawn(
        name: &'static str,
        body: impl FnOnce(Arc<AtomicBool>) + Send + 'static,
    ) -> Result<Self, AudioError> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || body(thread_stop))
            .map_err(|e| AudioError::Thread(e.to_string()))?;
        Ok(Self {
            stop,
            thread: Some(thread),
            name,
        })
    }
}

impl Drop for WatcherThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            join_timeout(h, JOIN_TIMEOUT, self.name);
        }
    }
}

/// A background thread that watches the microphone for the user talking over Emily and calls
/// `on_barge_in` when they do. Stops when dropped.
pub struct BargeInWatcher {
    _thread: WatcherThread,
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

    /// Like [`start`](Self::start), for a headset on the plain stream (no echo canceller):
    /// `is_speaking` says whether Emily's voice is playing (there is no echo link to ask), and
    /// the detector is stricter ([`HEADSET_FLOOR`], [`HEADSET_SPEECH_MS`]) because nothing
    /// removes what the earphones leak into the microphone.
    pub fn start_headset(
        hub: &MicHub,
        is_speaking: impl Fn() -> bool + Send + 'static,
        voice: Option<VoiceGate>,
        on_barge_in: impl Fn(BargeIn) + Send + 'static,
    ) -> Result<BargeInWatcher, AudioError> {
        let sub = hub.subscribe()?;
        let detector = BargeInDetector::with_voice(EarshotClassifier::new(), voice).headset();
        Self::spawn(sub, detector, move || (is_speaking(), 0.0), on_barge_in)
    }

    fn start_with<C: SpeechClassifier + Send + 'static>(
        sub: MicSubscription,
        link: EchoLink,
        classifier: C,
        voice: Option<VoiceGate>,
        on_barge_in: impl Fn(BargeIn) + Send + 'static,
    ) -> Result<BargeInWatcher, AudioError> {
        let detector = BargeInDetector::with_voice(classifier, voice);
        // Detection only happens while the unit is running and speech plays through it.
        let probe = move || {
            let speaking = link.is_active() && link.is_playing();
            let playback = if speaking {
                link.recent_playback_rms(PLAYBACK_WINDOW)
            } else {
                0.0
            };
            (speaking, playback)
        };
        Self::spawn(sub, detector, probe, on_barge_in)
    }

    /// Run `detector` over the subscription on its own thread. `probe` returns whether Emily
    /// is speaking and how loud her playback was lately.
    fn spawn<C: SpeechClassifier + Send + 'static>(
        sub: MicSubscription,
        detector: BargeInDetector<C>,
        probe: impl Fn() -> (bool, f32) + Send + 'static,
        on_barge_in: impl Fn(BargeIn) + Send + 'static,
    ) -> Result<BargeInWatcher, AudioError> {
        let thread = WatcherThread::spawn("emily-barge-in", move |stop| {
            watch(sub, detector, probe, stop, on_barge_in);
        })?;
        Ok(BargeInWatcher { _thread: thread })
    }
}

fn watch<C: SpeechClassifier>(
    sub: MicSubscription,
    mut detector: BargeInDetector<C>,
    probe: impl Fn() -> (bool, f32),
    stop: Arc<AtomicBool>,
    on_barge_in: impl Fn(BargeIn),
) {
    while !stop.load(Ordering::Acquire) {
        let Some(MicChunk { samples, end }) = sub.recv_timeout(POLL) else {
            if sub.is_closed() {
                return;
            }
            continue;
        };
        let (speaking, playback) = probe();
        if let Some(found) = detector.feed(&samples, end, speaking, playback) {
            on_barge_in(found);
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
                if let Some(b) = d.feed(&chunk, end, speaking, 0.0) {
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
                if let Some(b) = d.feed(&chunk, end, true, 0.0) {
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

    // ---- echo-aware ---------------------------------------------------------------------------

    /// A room with a speaker and a microphone: the microphone hears a scaled, delayed copy of
    /// the playback plus whatever the "user" does.
    struct Room {
        t0: Instant,
        n: u64,
        gain: f32,
        delay_chunks: usize,
        played: Vec<Vec<f32>>,
        rms_of: Vec<f32>,
    }

    impl Room {
        fn new(gain: f32) -> Self {
            Self {
                t0: Instant::now(),
                n: 0,
                gain,
                delay_chunks: 2,
                played: Vec::new(),
                rms_of: Vec::new(),
            }
        }

        /// One 20 ms chunk: Emily plays at `amp` (0: silent), the user talks at `user`.
        fn step(
            &mut self,
            d: &mut BargeInDetector<Marker>,
            amp: f32,
            user: f32,
        ) -> Option<BargeIn> {
            let g0 = self.n * CHUNK_SAMPLES as u64;
            let play: Vec<f32> = (0..CHUNK_SAMPLES as u64)
                .map(|i| {
                    let g = (g0 + i) as f32;
                    amp * ((0.05 * g + 0.3).sin() + 0.5 * (0.131 * g + 1.0).sin())
                })
                .collect();
            let level = rms(&play);
            self.played.push(play);
            self.rms_of.push(level);
            let k = self.played.len() - 1;
            let mic: Vec<f32> = (0..CHUNK_SAMPLES)
                .map(|i| {
                    let g = (g0 + i as u64) as f32;
                    let echo = k
                        .checked_sub(self.delay_chunks)
                        .map_or(0.0, |j| self.played[j][i] * self.gain);
                    echo + user * (0.9 * g + 0.7).sin()
                })
                .collect();
            let recent = self.rms_of[self.rms_of.len().saturating_sub(15)..]
                .iter()
                .fold(0.0f32, |m, v| m.max(*v));
            self.n += 1;
            let end = self.t0
                + Duration::from_secs_f64((self.n * CHUNK_SAMPLES as u64) as f64 / 16_000.0);
            d.feed(&mic, end, amp > 0.0, recent)
        }

        fn run(
            &mut self,
            d: &mut BargeInDetector<Marker>,
            ms: u32,
            amp: f32,
            user: f32,
        ) -> Option<BargeIn> {
            let mut fired = None;
            for _ in 0..ms / 20 {
                if let Some(b) = self.step(d, amp, user) {
                    fired.get_or_insert(b);
                }
            }
            fired
        }
    }

    #[test]
    fn echo_alone_never_fires() {
        for gain in [0.05, 0.15, 0.4] {
            let mut d = BargeInDetector::new(Marker);
            let mut room = Room::new(gain);
            assert!(
                room.run(&mut d, 6000, 0.3, 0.0).is_none(),
                "echo gain {gain}"
            );
            assert!(d.echo_logged, "the rejection is logged once (gain {gain})");
        }
    }

    #[test]
    fn echo_that_gets_louder_and_softer_never_fires() {
        let mut d = BargeInDetector::new(Marker);
        let mut room = Room::new(0.2);
        for amp in [0.1, 0.4, 0.15, 0.5, 0.05, 0.3, 0.2, 0.45] {
            assert!(room.run(&mut d, 700, amp, 0.0).is_none(), "amp {amp}");
        }
    }

    #[test]
    fn a_louder_user_over_the_echo_fires() {
        let mut d = BargeInDetector::new(Marker);
        let mut room = Room::new(0.15);
        assert!(room.run(&mut d, 2000, 0.3, 0.0).is_none());
        let b = room.run(&mut d, 1000, 0.3, 0.3).expect("the user is heard");
        assert!(b.speech_ms >= BARGE_IN_SPEECH_MS);
    }

    #[test]
    fn the_coupling_is_learned_and_kept_between_replies() {
        let mut d = BargeInDetector::new(Marker);
        let mut room = Room::new(0.1);
        room.run(&mut d, 3000, 0.3, 0.0);
        let learned = d.coupling;
        assert!(learned < INITIAL_COUPLING, "{learned}");
        assert!(learned > 0.05, "{learned}");
        // Emily stops, a pause, and the next reply starts: the estimate stays.
        room.run(&mut d, 1000, 0.0, 0.0);
        room.run(&mut d, 100, 0.3, 0.0);
        assert!(
            (d.coupling - learned).abs() < 0.05,
            "{} vs {learned}",
            d.coupling
        );
        // And the user is heard at once over the next reply, after its warm-up.
        assert!(room.run(&mut d, 1500, 0.3, 0.6).is_some());
    }

    #[test]
    fn headset_mode_needs_a_louder_and_longer_voice() {
        // 350 ms of a normal voice fires with the echo unit but not in headset mode.
        let mut d = BargeInDetector::new(Marker).headset();
        let mut room = Room::new(0.15);
        room.run(&mut d, 500, 0.0005, 0.0);
        assert!(
            room.run(&mut d, 400, 0.0005, 0.05).is_none(),
            "400 ms is short of 500"
        );
        let mut d = BargeInDetector::new(Marker).headset();
        let mut room = Room::new(0.15);
        room.run(&mut d, 500, 0.0005, 0.0);
        assert!(
            room.run(&mut d, 700, 0.0005, 0.05).is_some(),
            "a clear voice fires"
        );
    }

    #[test]
    fn headset_mode_has_no_warm_up() {
        // Speech from the very first moment of playback counts (no canceller to wait for).
        let mut d = BargeInDetector::new(Marker).headset();
        let mut room = Room::new(0.15);
        assert!(room.run(&mut d, 600, 0.0005, 0.05).is_some());
        let mut d = BargeInDetector::new(Marker);
        let mut room = Room::new(0.15);
        assert!(
            room.run(&mut d, 600, 0.0005, 0.05).is_none(),
            "the echo unit still waits"
        );
    }

    #[test]
    fn headset_mode_ignores_a_faint_leak_that_the_echo_unit_floor_would_accept() {
        // RMS 0.014: above ABS_FLOOR (0.005), below HEADSET_FLOOR (0.02).
        let mut plain = BargeInDetector::new(Marker);
        let mut room = Room::new(0.15);
        room.run(&mut plain, 500, 0.0005, 0.0);
        assert!(room.run(&mut plain, 800, 0.0005, 0.02).is_some());
        let mut headset = BargeInDetector::new(Marker).headset();
        let mut room = Room::new(0.15);
        room.run(&mut headset, 500, 0.0005, 0.0);
        assert!(room.run(&mut headset, 2000, 0.0005, 0.02).is_none());
    }

    #[test]
    fn with_silent_playback_any_speech_above_the_floor_counts() {
        let mut d = BargeInDetector::new(Marker);
        let mut room = Room::new(0.15);
        // "Playing" a very quiet reply: nothing to discount.
        room.run(&mut d, 500, 0.0005, 0.0);
        assert!(room.run(&mut d, 600, 0.0005, 0.05).is_some());
    }

    #[test]
    fn speech_below_the_floor_never_counts() {
        let mut d = BargeInDetector::new(Marker);
        let mut room = Room::new(0.15);
        room.run(&mut d, 500, 0.0005, 0.0);
        // About -60 dBFS: hiss, not a person.
        assert!(room.run(&mut d, 2000, 0.0005, 0.0015).is_none());
    }

    #[test]
    fn the_echo_and_the_voice_gate_must_both_agree() {
        // The gate calls loud audio "another voice" (see `ByLevel`): a loud user over the
        // echo is still not fired while it is judged to be somebody else.
        let mut d = gated();
        let mut room = Room::new(0.1);
        room.run(&mut d, 1000, 0.3, 0.0);
        assert!(room.run(&mut d, 3000, 0.3, 0.9).is_none());
    }
}
