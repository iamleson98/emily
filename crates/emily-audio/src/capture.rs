//! Microphone capture with VAD endpointing.
//!
//! A capture is fed either by its own input stream ([`Capture::start`], used by `emily listen`)
//! or by a subscription to the shared [`MicHub`] ([`Capture::start_from_hub`], used by the
//! assistant so the wake-word listener and the conversation share one device open). Both feed
//! the same [`Pipeline`]: resample → frame → classify → endpoint → accumulate.
//!
//! Threads:
//! * the **stream thread** (own-stream mode; see [`crate::source`]) owns the `!Send` cpal
//!   stream. Its realtime callback downmixes to mono into recycled pre-sized buffers and hands
//!   fixed 20 ms chunks over via a bounded channel; it never allocates or blocks.
//! * the **processing thread** runs the pipeline, emits events and accumulates the utterance.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::STT_SAMPLE_RATE;
use crate::error::AudioError;
use crate::hub::{MicHub, MicSubscription};
use crate::probe::ZeroProbe;
use crate::resample::StreamResampler;
use crate::source::{
    CpalSource, DeviceSelection, InputSource, InputStream, JOIN_TIMEOUT, POOL, RawChunk,
    join_timeout,
};
use crate::vad::{
    EarshotClassifier, EndpointConfig, EndpointEvent, Endpointer, FRAME_MS, FRAME_SAMPLES,
    SpeechClassifier, speech_window, trim_to_speech,
};
use crate::voice::{MIN_REJECT_MS, MIN_SCORED_MS, Verdict, VoiceGate};

/// Padding kept around speech when trimming.
const PAD_MS: usize = 200;
/// Gain applied to RMS for the UI level meter (speech RMS is typically 0.02–0.2).
const LEVEL_GAIN: f32 = 5.0;
/// How long a hub-fed capture waits for audio before re-checking for a stop request.
const POLL: Duration = Duration::from_millis(50);
/// With a voice gate: the speech judged is the last this-many milliseconds.
const VOICE_WINDOW_MS: usize = 1500;
/// With a voice gate: at most one judgement per this much new speech.
const VOICE_JUDGE_EVERY_MS: u32 = 500;
/// Frames after a speech frame still counted as speech when judging (word gaps).
const VOICE_HANG_FRAMES: usize = 4;
/// The final verdict looks at no more than this much of the kept speech (the latest part).
const VOICE_FINAL_MAX_FRAMES: usize = 500;

/// The "milliseconds" of an extension request that means "end now" ([`Capture::end_now`]).
const END_NOW: u32 = u32::MAX;

/// Options for [`Capture::start`] and [`Capture::start_from_hub`].
#[derive(Debug, Clone)]
pub struct CaptureOptions {
    /// Input device name; `None` (or an unknown name) uses the default input. Ignored by
    /// [`Capture::start_from_hub`] (the hub owns the device).
    pub device: Option<String>,
    /// Hard cap on recording length; [`CaptureEvent::MaxDurationReached`] fires when hit.
    pub max_duration: Duration,
    /// Trailing non-speech after speech that triggers [`CaptureEvent::SpeechEnded`].
    pub end_silence: Duration,
    /// Minimum speech needed before [`CaptureEvent::SpeechStarted`] fires.
    pub min_speech: Duration,
    /// Non-speech after speech that raises [`CaptureEvent::Paused`] (a snapshot of the audio so
    /// far, so a caller can start recognising it before the speaker is known to be done).
    /// `None` turns pause events off.
    pub pause_after: Option<Duration>,
    /// Tells the user's voice from other voices (a video, the TV). Speech judged to be someone
    /// else's does not count: it is left out of the recording, it cannot start an utterance and
    /// it does not stop one from ending. `None` keeps every voice.
    pub voice: Option<VoiceGate>,
}

/// Events emitted while recording.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureEvent {
    /// Speech was detected (once per capture).
    SpeechStarted,
    /// `end_silence` of non-speech followed speech (once per capture).
    SpeechEnded,
    /// The recording reached `max_duration`; further audio is discarded.
    MaxDurationReached,
    /// `pause_after` of non-speech followed speech (once per pause). `audio` is exactly what
    /// [`Capture::finish`] would return if the speaker stayed silent from here on (trimmed,
    /// 16 kHz mono; the final recording may carry a little more trailing quiet); in that case
    /// [`Utterance::pause_id`] equals `id`.
    Paused {
        /// Identifies this pause within the capture (1, 2, ...), for
        /// [`Capture::extend_end_silence`] and [`Utterance::pause_id`].
        id: u32,
        /// The snapshot.
        audio: Vec<f32>,
        /// How long the voice has been quiet (see [`Utterance::trailing_silence_ms`]): subtract
        /// it from "now" to get when the speaker really stopped.
        quiet_ms: u32,
    },
    /// Speech started again after a [`CaptureEvent::Paused`]: that snapshot is out of date and
    /// any extension of the end silence is over.
    Resumed,
}

/// A finished recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Utterance {
    /// Mono `f32` samples at 16 kHz, leading/trailing non-speech trimmed (~200 ms padding kept).
    /// If no speech was detected these are the untrimmed samples and `speech_ms` is 0.
    pub samples: Vec<f32>,
    /// Milliseconds of detected speech.
    pub speech_ms: u32,
    /// `true` when the input was digital silence: every sample was exactly zero across the
    /// first ~500 ms of the recording. macOS delivers a denied microphone permission this way
    /// (zeros, not an error), so callers should surface a permission hint instead of treating
    /// the recording as merely "no speech". Always `false` for recordings shorter than the
    /// probe window.
    pub silent_input: bool,
    /// The id of the [`CaptureEvent::Paused`] whose snapshot is exactly `samples` (no speech
    /// came after it), if any.
    pub pause_id: Option<u32>,
    /// The end silence had been extended ([`Capture::extend_end_silence`]) for that pause in
    /// time to take effect, so the speaker already got the longer wait.
    pub extended: bool,
    /// The voice gate's verdict on the kept audio; `None` when there is no gate.
    pub voice: Option<Verdict>,
    /// Milliseconds of speech left out because it was judged to be another voice.
    pub ignored_ms: u32,
    /// How long the voice had been quiet when this recording was finalised: the non-speech
    /// after the last speech, plus the endpointer's hangover (which keeps reporting speech for
    /// a moment after the voice stopped). Subtract it from "now" to get when the user really
    /// stopped talking. 0 when no speech was detected.
    pub trailing_silence_ms: u32,
}

/// A live microphone recording.
///
/// Dropping a `Capture` stops it: an own-stream capture stops the device and joins both worker
/// threads; a hub capture unsubscribes (the hub closes the device itself once nothing else
/// needs it).
pub struct Capture {
    level: Arc<AtomicU32>,
    stopped: Arc<AtomicBool>,
    /// Requested end-silence extension: pause id in the high 32 bits, milliseconds in the low
    /// 32 (0 = none). Read by the pipeline.
    extension: Arc<AtomicU64>,
    /// Own-stream mode: dropping it stops the device.
    stream: Option<Box<dyn Send + Sync>>,
    proc_thread: Option<JoinHandle<Utterance>>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Capture>();
};

impl Capture {
    /// Open the device and start recording immediately.
    ///
    /// Fails with [`AudioError::PermissionDenied`] / [`AudioError::NoInputDevice`] when the
    /// microphone cannot be used. Note that on macOS a denied microphone can also show up as
    /// an all-zero stream rather than an error; that case is logged as a warning and reported
    /// as [`Utterance::silent_input`].
    ///
    /// Waits at most 3 s for the device to open and fails with [`AudioError::Device`] if
    /// CoreAudio does not answer in time.
    ///
    /// This opens its own stream; inside the assistant use [`Capture::start_from_hub`] so the
    /// microphone is shared with the wake-word listener.
    pub fn start(
        opts: CaptureOptions,
    ) -> Result<(Capture, UnboundedReceiver<CaptureEvent>), AudioError> {
        let stream = CpalSource.open(&DeviceSelection {
            device: opts.device.clone(),
            avoid_bluetooth: false,
        })?;
        Self::start_on_stream(stream, &opts, EarshotClassifier::new())
    }

    fn start_on_stream<C: SpeechClassifier + Send + 'static>(
        stream: InputStream,
        opts: &CaptureOptions,
        classifier: C,
    ) -> Result<(Capture, UnboundedReceiver<CaptureEvent>), AudioError> {
        let InputStream {
            rate,
            rx,
            free_tx,
            overruns,
            guard,
            ..
        } = stream;
        // On error `guard` drops here and stops the device.
        let extension = Arc::new(AtomicU64::new(0));
        let pipeline = Pipeline::new(rate, opts, classifier, Arc::clone(&extension))?;
        let level = Arc::new(AtomicU32::new(0f32.to_bits()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = Worker {
            rx,
            free_tx,
            sink: Sink::new(pipeline, Arc::clone(&level), event_tx),
            stopped: Arc::clone(&stopped),
            overruns,
        };
        let proc_thread = thread::Builder::new()
            .name("emily-capture-proc".into())
            .spawn(move || worker.run())
            .map_err(|e| AudioError::Thread(e.to_string()))?;
        tracing::debug!(sample_rate = rate, "capture started");
        Ok((
            Capture {
                level,
                stopped,
                extension,
                stream: Some(guard),
                proc_thread: Some(proc_thread),
            },
            event_rx,
        ))
    }

    /// Start recording from the shared microphone hub: no device is opened here (the hub opens
    /// it if nothing else has).
    ///
    /// With `preroll_from`, the recording starts with the audio the hub captured since that
    /// instant (at most its ~2 s ring buffer; typically the end time of the wake phrase), joined
    /// seamlessly to the live audio, so speech that began before this call is not lost.
    ///
    /// Behaves like [`Capture::start`] otherwise (same VAD endpointing, trimming, events and
    /// [`Utterance::silent_input`]); `opts.device` is ignored. If the hub's stream fails while
    /// recording, the capture ends with what it has.
    pub fn start_from_hub(
        hub: &MicHub,
        opts: CaptureOptions,
        preroll_from: Option<Instant>,
    ) -> Result<(Capture, UnboundedReceiver<CaptureEvent>), AudioError> {
        Self::start_from_hub_with(hub, &opts, preroll_from, EarshotClassifier::new())
    }

    fn start_from_hub_with<C: SpeechClassifier + Send + 'static>(
        hub: &MicHub,
        opts: &CaptureOptions,
        preroll_from: Option<Instant>,
        classifier: C,
    ) -> Result<(Capture, UnboundedReceiver<CaptureEvent>), AudioError> {
        let extension = Arc::new(AtomicU64::new(0));
        let pipeline = Pipeline::new(STT_SAMPLE_RATE, opts, classifier, Arc::clone(&extension))?;
        let (sub, preroll) = match preroll_from {
            Some(since) => hub.subscribe_with_preroll(since)?,
            None => (hub.subscribe()?, Vec::new()),
        };
        let level = Arc::new(AtomicU32::new(0f32.to_bits()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = HubWorker {
            sub,
            preroll,
            sink: Sink::new(pipeline, Arc::clone(&level), event_tx),
            stopped: Arc::clone(&stopped),
        };
        let proc_thread = thread::Builder::new()
            .name("emily-capture-hub".into())
            .spawn(move || worker.run())
            .map_err(|e| AudioError::Thread(e.to_string()))?;
        tracing::debug!("capture started from the microphone hub");
        Ok((
            Capture {
                level,
                stopped,
                extension,
                stream: None,
                proc_thread: Some(proc_thread),
            },
            event_rx,
        ))
    }

    /// Stop recording and return the utterance (trimmed, 16 kHz mono).
    pub fn finish(mut self) -> Result<Utterance, AudioError> {
        self.shutdown()
            .ok_or_else(|| AudioError::Thread("capture processing thread panicked".into()))
    }

    /// Stop recording and discard everything.
    pub fn cancel(mut self) {
        let _ = self.shutdown();
    }

    /// Current input level, 0.0–1.0 (smoothed RMS with a fixed display gain).
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// Let the pause that raised [`CaptureEvent::Paused`] with this `id` last up to `total`
    /// non-speech before the recording ends (instead of the normal `end_silence`). It lasts
    /// until speech resumes; a stale `id`, or a recording that has already ended, ignores it.
    pub fn extend_end_silence(&self, id: u32, total: Duration) {
        let ms = u32::try_from(total.as_millis()).unwrap_or(u32::MAX);
        self.extension
            .store((u64::from(id) << 32) | u64::from(ms), Ordering::Release);
    }

    /// End the recording right now, but only if the pause that raised
    /// [`CaptureEvent::Paused`] with this `id` is still the current one (no speech since). The
    /// end is signalled as [`CaptureEvent::SpeechEnded`] within a frame or so. Race-safe: if
    /// speech resumes first, or `id` is stale, nothing ends and the recording goes on.
    pub fn end_now(&self, id: u32) {
        self.extension.store(
            (u64::from(id) << 32) | u64::from(END_NOW),
            Ordering::Release,
        );
    }

    /// Stop the stream (own-stream mode), let the processing thread drain and flush, and
    /// collect its result.
    ///
    /// Never blocks longer than about `2 * JOIN_TIMEOUT`: a thread stuck in CoreAudio is
    /// logged and detached rather than waited on forever.
    fn shutdown(&mut self) -> Option<Utterance> {
        drop(self.stream.take());
        self.stopped.store(true, Ordering::Release);
        self.proc_thread
            .take()
            .and_then(|h| join_timeout(h, JOIN_TIMEOUT, "capture processing"))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

// ---------------------------------------------------------------------------------------
// Processing threads
// ---------------------------------------------------------------------------------------

fn rms(x: &[f32]) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
}

/// Smooth the level: instant attack, slow release.
fn smooth_level(prev: f32, rms: f32) -> f32 {
    let target = (rms * LEVEL_GAIN).clamp(0.0, 1.0);
    if target >= prev {
        target
    } else {
        prev * 0.85 + target * 0.15
    }
}

/// What both capture modes do with 16 kHz-or-device-rate mono audio once they have it: meter
/// the level and run the pipeline. This is the shared processing code.
struct Sink<C> {
    pipeline: Pipeline<C>,
    level: Arc<AtomicU32>,
    cur_level: f32,
    events: UnboundedSender<CaptureEvent>,
}

impl<C: SpeechClassifier> Sink<C> {
    fn new(
        pipeline: Pipeline<C>,
        level: Arc<AtomicU32>,
        events: UnboundedSender<CaptureEvent>,
    ) -> Self {
        Self {
            pipeline,
            level,
            cur_level: 0.0,
            events,
        }
    }

    /// Process `mono` (device-rate for an own stream, 16 kHz from the hub). `metered` updates
    /// the UI level; pre-roll is replayed audio and must not move the meter.
    fn feed(&mut self, mono: &[f32], metered: bool) {
        if metered {
            self.cur_level = smooth_level(self.cur_level, rms(mono));
            self.level
                .store(self.cur_level.to_bits(), Ordering::Relaxed);
        }
        let events = &self.events;
        if let Err(e) = self.pipeline.push(mono, &mut |ev| {
            let _ = events.send(ev);
        }) {
            tracing::error!(error = %e, "capture processing error");
        }
    }

    fn finish(self) -> Utterance {
        let events = self.events;
        self.pipeline.finish(&mut |e| {
            let _ = events.send(e);
        })
    }
}

/// Own-stream capture: consumes the cpal stream's chunks.
struct Worker<C> {
    rx: Receiver<RawChunk>,
    free_tx: SyncSender<Vec<f32>>,
    sink: Sink<C>,
    stopped: Arc<AtomicBool>,
    overruns: Arc<AtomicU64>,
}

impl<C: SpeechClassifier> Worker<C> {
    fn run(mut self) -> Utterance {
        loop {
            match self.rx.recv_timeout(POLL) {
                Ok(chunk) => self.handle(chunk),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // Checked after every chunk too, so a wedged-but-still-producing stream cannot
            // keep this thread alive past `stop`.
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
        }
        // The stream is gone: drain what it left behind (bounded by the pool size).
        for _ in 0..POOL {
            let Ok(chunk) = self.rx.try_recv() else {
                break;
            };
            self.handle(chunk);
        }
        let dropped = self.overruns.load(Ordering::Relaxed);
        if dropped > 0 {
            tracing::warn!(
                dropped,
                "capture dropped audio chunks (processing fell behind)"
            );
        }
        self.sink.finish()
    }

    fn handle(&mut self, chunk: RawChunk) {
        let mut samples = chunk.samples;
        self.sink.feed(&samples, true);
        samples.clear();
        let _ = self.free_tx.try_send(samples);
    }
}

/// Hub capture: replays the pre-roll, then consumes the subscription.
struct HubWorker<C> {
    sub: MicSubscription,
    preroll: Vec<f32>,
    sink: Sink<C>,
    stopped: Arc<AtomicBool>,
}

/// Upper bound on chunks drained after a stop request (~10 s, the subscription queue size).
const DRAIN_MAX: usize = 512;

impl<C: SpeechClassifier> HubWorker<C> {
    fn run(mut self) -> Utterance {
        if !self.preroll.is_empty() {
            let preroll = std::mem::take(&mut self.preroll);
            self.sink.feed(&preroll, false);
        }
        loop {
            match self.sub.recv_timeout(POLL) {
                Some(chunk) => self.sink.feed(&chunk.samples, true),
                None if self.sub.is_closed() => {
                    tracing::warn!(
                        error = ?self.sub.close_error(),
                        "microphone hub closed during a capture; finishing with what was recorded"
                    );
                    break;
                }
                None => {}
            }
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
        }
        for chunk in self.sub.try_iter().take(DRAIN_MAX) {
            self.sink.feed(&chunk.samples, true);
        }
        // Unsubscribe before the (possibly slow) flush.
        drop(self.sub);
        self.sink.finish()
    }
}

/// What a [`CaptureEvent::Paused`] snapshot covered, to tell later whether the final recording
/// holds the same speech.
struct PausedSnapshot {
    id: u32,
    /// The sample range of the snapshot.
    range: Range<usize>,
    /// Frames of another voice inside it.
    others: usize,
    /// The last frame of the user's speech at that moment.
    last_speech_frame: Option<usize>,
}

/// Resample → frame → classify → endpoint → accumulate. Hardware-free and generic over the
/// classifier so it can be exercised with synthetic audio.
struct Pipeline<C> {
    resampler: StreamResampler,
    classifier: C,
    endpointer: Endpointer,
    samples: Vec<f32>,
    flags: Vec<bool>,
    max_samples: usize,
    max_reported: bool,
    zero_probe: ZeroProbe,
    silent_input: bool,
    /// Normal end silence, ms.
    base_end_ms: u32,
    /// Smoothed non-speech frames after speech that raise a pause; `None` = never.
    pause_frames: Option<u32>,
    /// Consecutive smoothed non-speech frames while speaking.
    silence_run: u32,
    pauses: u32,
    /// The pause in force.
    paused: Option<PausedSnapshot>,
    /// The end silence was extended for the pause in force.
    extended: bool,
    extension: Arc<AtomicU64>,
    cfg: EndpointConfig,
    voice: Option<VoiceGate>,
    gate: GateState,
    /// The final voice check, started at a pause and running meanwhile.
    early_verdict: Option<EarlyVerdict>,
}

/// The final voice check of the speech kept so far, scored on its own thread from a pause on
/// (the early transcript is made at the same time), so that the recording ending does not wait
/// for it. Valid only while the speech it scored is still exactly what the recording keeps.
struct EarlyVerdict {
    /// The speech frames scored (see [`Pipeline::kept_speech_frames`]).
    kept: Vec<usize>,
    handle: std::thread::JoinHandle<Verdict>,
}

/// What the pipeline remembers for the voice gate (unused without one).
#[derive(Default)]
struct GateState {
    /// The classifier's raw decision per frame, whether or not it was passed on.
    raw: Vec<bool>,
    /// Frames of speech left out as another voice.
    ignored: Vec<bool>,
    /// The latest verdict was "someone else": the endpointer is fed non-speech.
    blocked: bool,
    last: Option<Verdict>,
    /// Raw speech frames since the last judgement.
    since_judge: u32,
    /// A verdict that was not "someone else" has been seen.
    cleared: bool,
    /// `SpeechStarted` has been sent.
    started: bool,
    /// Windows judged, and how many of them were another voice (for the summary log).
    judged: u32,
    rejected: u32,
    /// Lowest and highest window score seen (for the summary log).
    min_score: Option<f32>,
    max_score: Option<f32>,
    /// The endpointer started but the first verdict is not in, so `SpeechStarted` is held.
    pending_start: bool,
}

impl<C: SpeechClassifier> Pipeline<C> {
    fn new(
        rate: u32,
        opts: &CaptureOptions,
        classifier: C,
        extension: Arc<AtomicU64>,
    ) -> Result<Self, AudioError> {
        let cfg = EndpointConfig {
            end_silence_ms: u32::try_from(opts.end_silence.as_millis()).unwrap_or(u32::MAX),
            min_speech_ms: u32::try_from(opts.min_speech.as_millis()).unwrap_or(u32::MAX),
            ..EndpointConfig::default()
        };
        let max_samples = (opts.max_duration.as_secs_f64() * f64::from(STT_SAMPLE_RATE)) as usize;
        Ok(Self {
            resampler: StreamResampler::new(rate, STT_SAMPLE_RATE)?,
            classifier,
            endpointer: Endpointer::new(cfg),
            samples: Vec::new(),
            flags: Vec::new(),
            max_samples,
            max_reported: false,
            zero_probe: ZeroProbe::new(rate),
            silent_input: false,
            base_end_ms: cfg.end_silence_ms,
            pause_frames: opts.pause_after.map(|d| {
                u32::try_from(d.as_millis().div_ceil(u128::from(FRAME_MS))).unwrap_or(u32::MAX)
            }),
            silence_run: 0,
            pauses: 0,
            paused: None,
            extended: false,
            extension,
            cfg,
            voice: opts.voice.clone(),
            gate: GateState::default(),
            early_verdict: None,
        })
    }

    /// The sample range [`Pipeline::finish`] would keep right now, if speech was detected.
    fn kept_range(&self) -> Option<Range<usize>> {
        let pad = PAD_MS * STT_SAMPLE_RATE as usize / 1000;
        if !self.endpointer.has_speech() {
            return None;
        }
        trim_to_speech(self.samples.len(), &self.flags, FRAME_SAMPLES, pad)
    }

    /// Apply a requested end-silence extension if it is for the pause in force.
    fn apply_extension(&mut self) {
        let raw = self.extension.load(Ordering::Acquire);
        if raw == 0 || !self.endpointer.is_speaking() {
            return;
        }
        let (id, ms) = ((raw >> 32) as u32, raw as u32);
        if self.paused.as_ref().is_some_and(|p| p.id == id) {
            if ms == END_NOW {
                // The next non-speech frame ends it; a speech frame instead resumes the pause
                // (which restores the normal end silence), so a late request cannot cut in.
                self.endpointer.set_end_silence_ms(0);
            } else {
                self.endpointer.set_end_silence_ms(ms.max(self.base_end_ms));
                self.extended = true;
            }
        }
    }

    /// Track pauses after one frame: raise `Paused` / `Resumed`.
    fn track_pause(&mut self, smoothed: bool, emit: &mut dyn FnMut(CaptureEvent)) {
        let Some(pause_frames) = self.pause_frames else {
            return;
        };
        if !self.endpointer.is_speaking() {
            return;
        }
        if smoothed {
            self.silence_run = 0;
            if self.paused.take().is_some() {
                self.extended = false;
                self.endpointer.set_end_silence_ms(self.base_end_ms);
                emit(CaptureEvent::Resumed);
            }
            return;
        }
        self.silence_run += 1;
        if self.silence_run == pause_frames
            && self.paused.is_none()
            && let Some(range) = self.kept_range()
        {
            self.pauses += 1;
            let audio = self.kept_audio(&range);
            let others = self.ignored_in(&range);
            self.paused = Some(PausedSnapshot {
                id: self.pauses,
                range,
                others,
                last_speech_frame: self.flags.iter().rposition(|&f| f),
            });
            self.flush_start(emit);
            self.start_early_verdict();
            emit(CaptureEvent::Paused {
                id: self.pauses,
                audio,
                quiet_ms: self.trailing_silence_ms(),
            });
        }
    }

    fn push(&mut self, mono: &[f32], emit: &mut dyn FnMut(CaptureEvent)) -> Result<(), AudioError> {
        if self.zero_probe.feed(mono) {
            self.silent_input = true;
            tracing::warn!(
                "microphone is delivering only silence (exact zeros); macOS may be denying access — \
                 check System Settings → Privacy & Security → Microphone"
            );
        }
        let out = self.resampler.push(mono)?;
        self.ingest(&out, emit);
        Ok(())
    }

    fn ingest(&mut self, resampled: &[f32], emit: &mut dyn FnMut(CaptureEvent)) {
        let room = self.max_samples.saturating_sub(self.samples.len());
        self.samples
            .extend_from_slice(&resampled[..resampled.len().min(room)]);

        while (self.flags.len() + 1) * FRAME_SAMPLES <= self.samples.len() {
            let start = self.flags.len() * FRAME_SAMPLES;
            let frame = &self.samples[start..start + FRAME_SAMPLES];
            let raw = self.classifier.is_speech(frame);
            let fed = if self.voice.is_some() {
                self.gate.raw.push(raw);
                raw && !self.gate.blocked
            } else {
                raw
            };
            self.apply_extension();
            let (smoothed, event) = self.endpointer.push(fed);
            self.flags.push(smoothed);
            if self.voice.is_some() {
                self.gate.ignored.push(self.gate.blocked);
                self.gate.since_judge += u32::from(raw);
            }
            self.track_pause(smoothed, emit);
            self.handle_event(event, emit);
            if self.voice.is_some() {
                self.maybe_judge(raw, emit);
            }
        }

        if !self.max_reported && self.samples.len() >= self.max_samples {
            self.max_reported = true;
            emit(CaptureEvent::MaxDurationReached);
        }
    }

    /// Pass an endpointer event on. With a voice gate, `SpeechStarted` waits for the first
    /// verdict that is not "someone else" (video-only speech must never start an utterance).
    fn handle_event(&mut self, event: Option<EndpointEvent>, emit: &mut dyn FnMut(CaptureEvent)) {
        match event {
            Some(EndpointEvent::SpeechStarted) => {
                if self.voice.is_none() || self.gate.cleared {
                    self.gate.started = true;
                    emit(CaptureEvent::SpeechStarted);
                } else {
                    self.gate.pending_start = true;
                }
            }
            Some(EndpointEvent::SpeechEnded) => {
                self.flush_start(emit);
                emit(CaptureEvent::SpeechEnded);
            }
            None => {}
        }
    }

    /// Send a held `SpeechStarted`.
    fn flush_start(&mut self, emit: &mut dyn FnMut(CaptureEvent)) {
        if self.gate.pending_start {
            self.gate.pending_start = false;
            self.gate.started = true;
            emit(CaptureEvent::SpeechStarted);
        }
    }

    /// Judge the last ~1.5 s of speech, at most once per 500 ms of new speech.
    fn maybe_judge(&mut self, raw: bool, emit: &mut dyn FnMut(CaptureEvent)) {
        let Some(gate) = &self.voice else { return };
        if !raw || self.gate.since_judge * FRAME_MS < VOICE_JUDGE_EVERY_MS {
            return;
        }
        let (audio, ms) = speech_window(
            &self.samples,
            &self.gate.raw,
            window_frames(),
            VOICE_HANG_FRAMES,
        );
        if ms < MIN_SCORED_MS {
            return;
        }
        self.gate.since_judge = 0;
        let verdict = gate.judge(&audio, ms);
        self.gate.last = Some(verdict);
        self.gate.judged += 1;
        self.gate.rejected += u32::from(verdict.is_not_mine());
        if let Some(score) = verdict.score() {
            self.gate.min_score = Some(self.gate.min_score.map_or(score, |m| m.min(score)));
            self.gate.max_score = Some(self.gate.max_score.map_or(score, |m| m.max(score)));
        }
        if verdict.is_not_mine() {
            self.reject_window(emit);
        } else {
            self.accept_window(emit);
        }
    }

    /// The last window was another voice: it stops counting, and the endpointer hears
    /// non-speech until a later window says otherwise.
    fn reject_window(&mut self, emit: &mut dyn FnMut(CaptureEvent)) {
        self.gate.blocked = true;
        // The speech just rejected must not linger as hangover.
        self.endpointer.clear_hangover();
        let n = self.flags.len();
        for i in n.saturating_sub(window_frames())..n {
            self.flags[i] = false;
            self.gate.ignored[i] = true;
        }
        if self.flags.iter().any(|&f| f) {
            self.flush_start(emit);
        } else if !self.gate.started {
            // Nothing of the user's so far: forget the utterance that was starting.
            self.endpointer = Endpointer::new(self.cfg);
            self.gate.pending_start = false;
            self.gate.cleared = false;
            self.silence_run = 0;
            self.extended = false;
            if self.paused.take().is_some() {
                emit(CaptureEvent::Resumed);
            }
        }
    }

    /// The last window was not another voice: the speech that was held back counts after all.
    fn accept_window(&mut self, emit: &mut dyn FnMut(CaptureEvent)) {
        self.gate.cleared = true;
        if self.gate.blocked {
            self.gate.blocked = false;
            let n = self.flags.len();
            let start = n.saturating_sub(window_frames());
            if self.endpointer.has_speech() {
                for i in start..n {
                    self.gate.ignored[i] = false;
                    if self.gate.raw[i] {
                        self.flags[i] = true;
                    }
                }
            } else {
                // The endpointer heard nothing while blocked: let it hear the window now.
                self.endpointer = Endpointer::new(self.cfg);
                for i in start..n {
                    let (smoothed, event) = self.endpointer.push(self.gate.raw[i]);
                    self.flags[i] = smoothed;
                    self.gate.ignored[i] = false;
                    self.handle_event(event, emit);
                }
            }
        }
        self.flush_start(emit);
    }

    /// Does the snapshot of a pause hold exactly the speech of the final `range`? The snapshot
    /// is taken moments after the voice stops, so it carries less trailing quiet than the
    /// final recording (up to `PAD_MS` of it); that quiet is not speech, so it does not make
    /// the early transcript any less valid. Same start, same last speech frame and the same
    /// frames of other voices inside the snapshot are what count.
    fn snapshot_covers_same_speech(&self, p: &PausedSnapshot, range: &Range<usize>) -> bool {
        p.range.start == range.start
            && p.range.end <= range.end
            && p.last_speech_frame == self.flags.iter().rposition(|&f| f)
            && p.others == self.ignored_in(&p.range)
            && self.ignored_in(range) == p.others
    }

    /// `samples[range]` without the frames of another voice.
    fn kept_audio(&self, range: &Range<usize>) -> Vec<f32> {
        if self.ignored_in(range) == 0 {
            return self.samples[range.clone()].to_vec();
        }
        let mut out = Vec::with_capacity(range.len());
        let mut pos = range.start;
        while pos < range.end {
            let frame = pos / FRAME_SAMPLES;
            let end = ((frame + 1) * FRAME_SAMPLES).min(range.end);
            if !self.gate.ignored.get(frame).copied().unwrap_or(false) {
                out.extend_from_slice(&self.samples[pos..end]);
            }
            pos = end;
        }
        out
    }

    /// How many frames overlapping `range` are another voice.
    fn ignored_in(&self, range: &Range<usize>) -> usize {
        if self.voice.is_none() || range.is_empty() {
            return 0;
        }
        let first = range.start / FRAME_SAMPLES;
        let last = (range.end - 1) / FRAME_SAMPLES;
        (first..=last)
            .filter(|&i| self.gate.ignored.get(i).copied().unwrap_or(false))
            .count()
    }

    /// The frames of the speech that is kept, latest [`VOICE_FINAL_MAX_FRAMES`] at most, in order.
    fn kept_speech_frames(&self) -> Vec<usize> {
        let mut kept: Vec<usize> = (0..self.flags.len())
            .rev()
            .filter(|&i| self.flags[i])
            .take(VOICE_FINAL_MAX_FRAMES)
            .collect();
        kept.reverse();
        kept
    }

    /// The samples of `frames` (from [`Pipeline::kept_speech_frames`]), joined.
    fn speech_of(&self, frames: &[usize]) -> Vec<f32> {
        let mut samples = Vec::with_capacity(frames.len() * FRAME_SAMPLES);
        for &i in frames {
            samples.extend_from_slice(&self.samples[i * FRAME_SAMPLES..(i + 1) * FRAME_SAMPLES]);
        }
        samples
    }

    /// Start the final voice check now, at a pause, in the background: scoring takes tens of
    /// milliseconds (up to about 150 ms for a long answer) and would otherwise run after the
    /// recording ends, in front of the transcript. It is used only if no speech comes after
    /// (see [`Pipeline::final_verdict`]). Nothing to do for speech too short to be scored, or
    /// while an earlier check is still running (the final one then runs as before).
    fn start_early_verdict(&mut self) {
        let Some(gate) = self.voice.clone() else {
            return;
        };
        let kept = self.kept_speech_frames();
        let ms = kept.len() as u32 * FRAME_MS;
        if ms < MIN_SCORED_MS {
            return;
        }
        if let Some(early) = &self.early_verdict
            && (early.kept == kept || !early.handle.is_finished())
        {
            return;
        }
        let samples = self.speech_of(&kept);
        self.early_verdict = std::thread::Builder::new()
            .name("voice-final-check".into())
            .spawn(move || gate.judge(&samples, ms))
            .ok()
            .map(|handle| EarlyVerdict { kept, handle });
    }

    /// The gate's verdict on the speech that was kept (the latest part of it): the one started
    /// at a pause when that scored this very speech, else scored now.
    fn final_verdict(&mut self) -> Option<Verdict> {
        let gate = self.voice.clone()?;
        let kept = self.kept_speech_frames();
        let early = self.early_verdict.take();
        if kept.is_empty() {
            return Some(match self.gate.last {
                Some(v) if v.is_not_mine() && self.gate.ignored.iter().any(|&g| g) => v,
                _ => Verdict::Unsure(None),
            });
        }
        let ms = kept.len() as u32 * FRAME_MS;
        let early = early
            .filter(|e| e.kept == kept)
            .and_then(|e| e.handle.join().ok());
        if early.is_some() {
            tracing::debug!("final voice check was already done at the pause");
        }
        let verdict = early.unwrap_or_else(|| gate.judge(&self.speech_of(&kept), ms));
        Some(whole_recording_verdict(verdict, ms))
    }

    fn finish(mut self, emit: &mut dyn FnMut(CaptureEvent)) -> Utterance {
        match self.resampler.finish() {
            Ok(tail) => self.ingest(&tail, emit),
            Err(e) => tracing::error!(error = %e, "failed to flush resampler"),
        }
        let voice = self.final_verdict();
        let ignored_ms = self
            .gate
            .ignored
            .iter()
            .zip(&self.gate.raw)
            .filter(|&(&ig, &raw)| ig && raw)
            .count() as u32
            * FRAME_MS;
        if self.voice.is_some() {
            // One line per recording, to tune the thresholds from real use (scores only).
            tracing::info!(
                windows = self.gate.judged,
                other_voice_windows = self.gate.rejected,
                min_score = ?self.gate.min_score,
                max_score = ?self.gate.max_score,
                final_score = ?voice.and_then(Verdict::score),
                ignored_ms,
                "voice check"
            );
        }
        if let Some(range) = self.kept_range() {
            self.flush_start(emit);
            let matched = self
                .paused
                .as_ref()
                .filter(|p| self.snapshot_covers_same_speech(p, &range))
                .map(|p| p.id);
            let speech_ms = if self.voice.is_some() {
                let kept = self.flags.iter().filter(|&&f| f).count() as u32 * FRAME_MS;
                self.endpointer.speech_ms().min(kept)
            } else {
                self.endpointer.speech_ms()
            };
            let trailing_silence_ms = self.trailing_silence_ms();
            return Utterance {
                samples: self.kept_audio(&range),
                speech_ms,
                silent_input: self.silent_input,
                pause_id: matched,
                extended: matched.is_some() && self.extended,
                voice,
                ignored_ms,
                trailing_silence_ms,
            };
        }
        Utterance {
            samples: self.samples,
            speech_ms: 0,
            silent_input: self.silent_input,
            pause_id: None,
            extended: false,
            voice,
            ignored_ms,
            trailing_silence_ms: 0,
        }
    }

    /// See [`Utterance::trailing_silence_ms`].
    fn trailing_silence_ms(&self) -> u32 {
        let Some(last) = self.flags.iter().rposition(|&f| f) else {
            return 0;
        };
        let quiet_frames = (self.flags.len() - 1 - last) as u32;
        quiet_frames * FRAME_MS + self.cfg.hangover_ms
    }
}

/// The judged window, in frames.
fn window_frames() -> usize {
    VOICE_WINDOW_MS / FRAME_MS as usize
}

/// The verdict on a whole recording holding `ms` of speech: with too little speech for a low
/// score to mean anything (a one-syllable answer), it counts as the user's.
fn whole_recording_verdict(verdict: Verdict, ms: u32) -> Verdict {
    match verdict {
        Verdict::NotMine(s) if ms < MIN_REJECT_MS => Verdict::Unsure(Some(s)),
        verdict => verdict,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::hub::MicFeeder;
    use crate::voice::VoiceGate;

    /// Energy-threshold classifier for synthetic audio.
    struct Energy;
    impl SpeechClassifier for Energy {
        fn is_speech(&mut self, frame: &[f32]) -> bool {
            rms(frame) > 0.1
        }
    }

    fn opts(max_secs: u64) -> CaptureOptions {
        CaptureOptions {
            device: None,
            max_duration: Duration::from_secs(max_secs),
            end_silence: Duration::from_millis(400),
            min_speech: Duration::from_millis(100),
            pause_after: None,
            voice: None,
        }
    }

    fn tone(n: usize) -> Vec<f32> {
        (0..n).map(|i| (i as f32 * 0.3).sin() * 0.5).collect()
    }

    fn run(audio: &[f32], max_secs: u64) -> (Utterance, Vec<CaptureEvent>) {
        let mut p = Pipeline::new(16_000, &opts(max_secs), Energy, Arc::default()).unwrap();
        let mut events = Vec::new();
        for block in audio.chunks(700) {
            p.push(block, &mut |e| events.push(e)).unwrap();
        }
        let u = p.finish(&mut |e| events.push(e));
        (u, events)
    }

    #[test]
    fn pipeline_detects_trims_and_emits_events() {
        let mut audio = vec![0.0; 16_000]; // 1 s silence
        audio.extend(tone(16_000)); // 1 s speech
        audio.extend(vec![0.0; 16_000]); // 1 s silence
        let (u, events) = run(&audio, 30);
        assert_eq!(
            events,
            vec![CaptureEvent::SpeechStarted, CaptureEvent::SpeechEnded]
        );
        assert!(u.speech_ms >= 900 && u.speech_ms <= 1300, "{}", u.speech_ms);
        // 1 s speech + hangover (~150 ms) + 2 x 200 ms padding
        assert!(u.samples.len() > 16_000 && u.samples.len() < 16_000 + 16_000 * 7 / 10);
    }

    fn pause_opts(pause_ms: Option<u64>, end_ms: u64) -> CaptureOptions {
        CaptureOptions {
            end_silence: Duration::from_millis(end_ms),
            pause_after: pause_ms.map(Duration::from_millis),
            ..opts(30)
        }
    }

    /// Feed `audio` in blocks; returns the events and the pipeline (not finished).
    fn feed(p: &mut Pipeline<Energy>, audio: &[f32], events: &mut Vec<CaptureEvent>) {
        for block in audio.chunks(700) {
            p.push(block, &mut |e| events.push(e)).unwrap();
        }
    }

    fn silence(ms: usize) -> Vec<f32> {
        vec![0.0001; ms * 16]
    }

    #[test]
    fn pause_fires_once_with_the_snapshot_the_final_result_would_be() {
        let mut p =
            Pipeline::new(16_000, &pause_opts(Some(300), 800), Energy, Arc::default()).unwrap();
        let mut events = Vec::new();
        feed(&mut p, &tone(16_000), &mut events);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, CaptureEvent::Paused { .. }))
        );
        feed(&mut p, &silence(600), &mut events); // past the pause, before the end
        let pauses: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, CaptureEvent::Paused { .. }))
            .collect();
        assert_eq!(pauses.len(), 1, "{events:?}");
        assert!(!events.contains(&CaptureEvent::SpeechEnded));
        feed(&mut p, &silence(1000), &mut events);
        assert!(events.contains(&CaptureEvent::SpeechEnded));
        let CaptureEvent::Paused {
            id,
            audio,
            quiet_ms,
        } = events
            .iter()
            .find(|e| matches!(e, CaptureEvent::Paused { .. }))
            .unwrap()
            .clone()
        else {
            unreachable!()
        };
        let expected = 300 + p.cfg.hangover_ms;
        assert!(
            (expected - FRAME_MS..=expected + FRAME_MS).contains(&quiet_ms),
            "the quiet time is the pause plus the hangover: {quiet_ms} vs {expected}"
        );
        let u = p.finish(&mut |_| {});
        assert_eq!(u.pause_id, Some(id));
        assert_eq!(u.samples, audio, "same audio the transcriber would get");
        assert!(!u.extended);
    }

    #[test]
    fn resumed_speech_allows_a_new_pause_and_invalidates_the_old_snapshot() {
        let mut p =
            Pipeline::new(16_000, &pause_opts(Some(300), 800), Energy, Arc::default()).unwrap();
        let mut events = Vec::new();
        feed(&mut p, &tone(8_000), &mut events);
        feed(&mut p, &silence(600), &mut events);
        feed(&mut p, &tone(8_000), &mut events);
        feed(&mut p, &silence(600), &mut events);
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match e {
                CaptureEvent::SpeechStarted => "start",
                CaptureEvent::Paused { id: 1, .. } => "pause1",
                CaptureEvent::Paused { id: 2, .. } => "pause2",
                CaptureEvent::Resumed => "resumed",
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(kinds, ["start", "pause1", "resumed", "pause2"]);
        // Speech after the last pause makes it stale.
        feed(&mut p, &tone(4_000), &mut events);
        let u = p.finish(&mut |_| {});
        assert_eq!(u.pause_id, None);
    }

    /// A pipeline that has heard 0.5 s of speech and 0.6 s of silence: pause 1 is raised and the
    /// recording would normally last until 1.5 s of silence.
    fn paused_pipeline(ext: &Arc<AtomicU64>) -> (Pipeline<Energy>, Vec<CaptureEvent>) {
        let mut p = Pipeline::new(
            16_000,
            &pause_opts(Some(300), 1500),
            Energy,
            Arc::clone(ext),
        )
        .unwrap();
        let mut events = Vec::new();
        feed(&mut p, &tone(8_000), &mut events);
        feed(&mut p, &silence(600), &mut events);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CaptureEvent::Paused { id: 1, .. }))
        );
        assert!(!events.contains(&CaptureEvent::SpeechEnded));
        (p, events)
    }

    fn end_now_request(id: u32) -> u64 {
        (u64::from(id) << 32) | u64::from(END_NOW)
    }

    #[test]
    fn a_quick_pause_snapshot_still_matches_the_final_recording() {
        // The snapshot is taken long before PAD_MS of quiet has passed; the final recording has
        // the full padding but the same speech, so the early transcript still stands for it.
        let mut p = Pipeline::new(
            16_000,
            &pause_opts(Some(32), 1500),
            Energy,
            Arc::new(AtomicU64::new(0)),
        )
        .unwrap();
        let mut events = Vec::new();
        feed(&mut p, &tone(2_000), &mut events);
        feed(&mut p, &silence(1_800), &mut events);
        let snapshot = events.iter().find_map(|e| match e {
            CaptureEvent::Paused { audio, .. } => Some(audio.len()),
            _ => None,
        });
        let u = p.finish(&mut |_| {});
        assert_eq!(u.pause_id, Some(1), "{events:?}");
        assert!(u.samples.len() > snapshot.unwrap());
    }

    #[test]
    fn end_now_ends_the_current_pause_at_once() {
        let ext = Arc::new(AtomicU64::new(0));
        let (mut p, mut events) = paused_pipeline(&ext);
        ext.store(end_now_request(1), Ordering::Release);
        feed(&mut p, &silence(100), &mut events);
        assert!(events.contains(&CaptureEvent::SpeechEnded), "{events:?}");
        let u = p.finish(&mut |_| {});
        // The snapshot the early transcript was made from is exactly what is returned.
        assert_eq!(u.pause_id, Some(1));
        assert!(!u.extended);
    }

    #[test]
    fn end_now_for_another_pause_does_nothing() {
        let ext = Arc::new(AtomicU64::new(0));
        let (mut p, mut events) = paused_pipeline(&ext);
        ext.store(end_now_request(7), Ordering::Release);
        feed(&mut p, &silence(600), &mut events);
        assert!(!events.contains(&CaptureEvent::SpeechEnded), "{events:?}");
    }

    #[test]
    fn end_now_loses_the_race_against_resumed_speech() {
        let ext = Arc::new(AtomicU64::new(0));
        let (mut p, mut events) = paused_pipeline(&ext);
        // Speech comes back in the same stretch of audio the request is applied to.
        ext.store(end_now_request(1), Ordering::Release);
        feed(&mut p, &tone(4_000), &mut events);
        assert!(events.contains(&CaptureEvent::Resumed));
        assert!(!events.contains(&CaptureEvent::SpeechEnded), "{events:?}");
        // The request is stale now: a new quiet stretch ends only after the normal silence.
        feed(&mut p, &silence(1000), &mut events);
        assert!(!events.contains(&CaptureEvent::SpeechEnded), "{events:?}");
        feed(&mut p, &silence(1000), &mut events);
        assert!(events.contains(&CaptureEvent::SpeechEnded));
    }

    #[test]
    fn trailing_silence_counts_from_when_the_voice_stopped() {
        let (u, _) = run(&[tone(16_000), silence(700)].concat(), 30);
        // 700 ms of quiet after the tone, give or take a frame.
        assert!(
            (650..=900).contains(&u.trailing_silence_ms),
            "{}",
            u.trailing_silence_ms
        );
        let (u, _) = run(&silence(1000), 30);
        assert_eq!(u.trailing_silence_ms, 0);
    }

    #[test]
    fn no_pause_events_without_pause_after() {
        let mut audio = tone(16_000);
        audio.extend(silence(2000));
        audio.extend(tone(8_000));
        let (u, events) = run(&audio, 30);
        assert_eq!(
            events,
            vec![CaptureEvent::SpeechStarted, CaptureEvent::SpeechEnded]
        );
        assert_eq!(u.pause_id, None);
    }

    #[test]
    fn extending_the_end_silence_delays_the_end_until_speech_resumes() {
        let ext = Arc::new(AtomicU64::new(0));
        let mut p = Pipeline::new(
            16_000,
            &pause_opts(Some(300), 800),
            Energy,
            Arc::clone(&ext),
        )
        .unwrap();
        let mut events = Vec::new();
        feed(&mut p, &tone(8_000), &mut events);
        feed(&mut p, &silence(600), &mut events);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CaptureEvent::Paused { id: 1, .. }))
        );
        // A stale id does nothing.
        ext.store((7u64 << 32) | 3000, Ordering::Release);
        feed(&mut p, &silence(600), &mut events);
        assert!(
            events.contains(&CaptureEvent::SpeechEnded),
            "stale id ignored"
        );

        // Now the real thing, on a fresh pipeline: extend to 2 s.
        let ext = Arc::new(AtomicU64::new(0));
        let mut p = Pipeline::new(
            16_000,
            &pause_opts(Some(300), 800),
            Energy,
            Arc::clone(&ext),
        )
        .unwrap();
        let mut events = Vec::new();
        feed(&mut p, &tone(8_000), &mut events);
        feed(&mut p, &silence(600), &mut events);
        ext.store((1u64 << 32) | 2000, Ordering::Release);
        feed(&mut p, &silence(1000), &mut events); // 1.6 s of silence: past 800 ms
        assert!(!events.contains(&CaptureEvent::SpeechEnded), "{events:?}");
        feed(&mut p, &silence(1000), &mut events);
        assert!(events.contains(&CaptureEvent::SpeechEnded));
        let u = p.finish(&mut |_| {});
        assert_eq!(u.pause_id, Some(1));
        assert!(u.extended);

        // Speech resuming restores the normal end silence.
        let ext = Arc::new(AtomicU64::new(0));
        let mut p = Pipeline::new(
            16_000,
            &pause_opts(Some(300), 800),
            Energy,
            Arc::clone(&ext),
        )
        .unwrap();
        let mut events = Vec::new();
        feed(&mut p, &tone(8_000), &mut events);
        feed(&mut p, &silence(600), &mut events);
        ext.store((1u64 << 32) | 2000, Ordering::Release);
        feed(&mut p, &silence(200), &mut events);
        feed(&mut p, &tone(8_000), &mut events);
        assert!(events.contains(&CaptureEvent::Resumed));
        feed(&mut p, &silence(1200), &mut events);
        assert!(
            events.contains(&CaptureEvent::SpeechEnded),
            "back to 800 ms"
        );
    }

    #[test]
    fn pipeline_without_speech_returns_untrimmed() {
        let audio = vec![0.0; 24_000];
        let (u, events) = run(&audio, 30);
        assert!(events.is_empty());
        assert_eq!(u.speech_ms, 0);
        assert_eq!(u.samples.len(), 24_000);
        assert!(u.silent_input, "1.5 s of exact zeros is a silent input");
    }

    #[test]
    fn silent_input_false_for_speech_and_quiet_noise() {
        let mut audio = vec![0.0; 4_000]; // 250 ms of lead-in zeros is fine
        audio.extend(tone(16_000));
        let (u, _) = run(&audio, 30);
        assert!(!u.silent_input);

        // Very quiet but non-zero noise is a live mic, not a denied one.
        let (u, _) = run(&vec![0.0001; 24_000], 30);
        assert!(!u.silent_input);
        assert_eq!(u.speech_ms, 0);
    }

    #[test]
    fn silent_input_false_when_shorter_than_probe_window() {
        let (u, _) = run(&vec![0.0; 4_000], 30); // 250 ms < 500 ms probe
        assert!(!u.silent_input);
    }

    #[test]
    fn silent_input_stays_true_when_speech_follows_silent_probe_window() {
        let mut audio = vec![0.0; 16_000];
        audio.extend(tone(16_000));
        // The probe window (500 ms) was all zeros, so the flag is set even though speech follows.
        let (u, _) = run(&audio, 30);
        assert!(u.silent_input);
    }

    #[test]
    fn worker_stops_even_if_source_keeps_producing() {
        let (data_tx, rx) = mpsc::sync_channel::<RawChunk>(POOL);
        let (free_tx, _free_rx) = mpsc::sync_channel::<Vec<f32>>(POOL);
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            rx,
            free_tx,
            sink: Sink::new(
                Pipeline::new(16_000, &opts(30), Energy, Arc::default()).unwrap(),
                Arc::new(AtomicU32::new(0)),
                event_tx,
            ),
            stopped: Arc::clone(&stopped),
            overruns: Arc::new(AtomicU64::new(0)),
        };
        let producer_stop = Arc::new(AtomicBool::new(false));
        let ps = Arc::clone(&producer_stop);
        let producer = thread::spawn(move || {
            while !ps.load(Ordering::Relaxed) {
                let _ = data_tx.try_send(RawChunk {
                    samples: vec![0.0; 160],
                    end: Instant::now(),
                });
                thread::sleep(Duration::from_millis(1));
            }
        });
        let h = thread::spawn(move || worker.run());
        thread::sleep(Duration::from_millis(50));
        stopped.store(true, Ordering::Release);
        let u = join_timeout(h, Duration::from_secs(2), "worker").expect("worker must stop");
        assert!(!u.samples.is_empty());
        producer_stop.store(true, Ordering::Relaxed);
        producer.join().unwrap();
    }

    #[test]
    fn pipeline_caps_at_max_duration() {
        let audio = tone(16_000 * 3);
        let (u, events) = run(&audio, 1);
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == CaptureEvent::MaxDurationReached)
                .count(),
            1
        );
        assert_eq!(u.samples.len(), 16_000);
    }

    #[test]
    fn pipeline_resamples_from_device_rate() {
        let mut p = Pipeline::new(48_000, &opts(30), Energy, Arc::default()).unwrap();
        let mut events = Vec::new();
        let audio: Vec<f32> = (0..48_000 * 2)
            .map(|i| {
                if (24_000..72_000).contains(&i) {
                    (i as f32 * 0.1).sin() * 0.5
                } else {
                    0.0
                }
            })
            .collect();
        for block in audio.chunks(1000) {
            p.push(block, &mut |e| events.push(e)).unwrap();
        }
        let u = p.finish(&mut |e| events.push(e));
        assert!(events.contains(&CaptureEvent::SpeechStarted));
        assert!(u.speech_ms >= 800);
    }

    #[test]
    fn level_attacks_fast_and_decays() {
        let up = smooth_level(0.0, 0.1);
        assert!((up - 0.5).abs() < 1e-6);
        let down = smooth_level(up, 0.0);
        assert!(down < up && down > 0.0);
        assert_eq!(smooth_level(0.0, 10.0), 1.0);
    }

    // ---- hub-fed capture -------------------------------------------------------------------

    fn ramp(from: usize, n: usize) -> Vec<f32> {
        (from..from + n).map(|i| i as f32 * 1e-5).collect()
    }

    fn index_of(v: f32) -> usize {
        (v / 1e-5).round() as usize
    }

    /// Push `n` ramp samples starting at index `from`, stamped as if sample 0 was captured at
    /// `t0`, and wait until the hub has handed them on.
    fn push_ramp(
        feeder: &MicFeeder,
        sub_probe: &MicSubscription,
        t0: Instant,
        from: usize,
        n: usize,
    ) {
        let end = t0 + Duration::from_secs_f64((from + n) as f64 / 16_000.0);
        assert!(feeder.push_at(&ramp(from, n), end));
        // A probe subscription sees every chunk the capture's subscription does; wait for it.
        let want = (from + n) / 320;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut seen = from / 320;
        while seen < want {
            assert!(Instant::now() < deadline, "hub did not deliver in time");
            if sub_probe.recv_timeout(Duration::from_millis(20)).is_some() {
                seen += 1;
            }
        }
    }

    #[test]
    fn hub_capture_prepends_preroll_and_joins_it_to_the_live_audio() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let probe = hub.subscribe().unwrap(); // keeps the stream open, like the wake listener
        let t0 = Instant::now();
        push_ramp(&feeder, &probe, t0, 0, 16_000); // 1 s of history

        // Start from 0.4 s: the capture must begin exactly there.
        let since = t0 + Duration::from_millis(400);
        let (cap, _events) = Capture::start_from_hub(&hub, opts(30), Some(since)).expect("start");
        // (Real VAD in `start_from_hub`: only the sample bookkeeping matters here, and with
        // no detected speech the utterance is returned untrimmed.)
        push_ramp(&feeder, &probe, t0, 16_000, 8_000); // 0.5 s live
        let u = cap.finish().unwrap();
        assert_eq!(
            index_of(u.samples[0]),
            6_400,
            "starts at the requested instant"
        );
        assert_eq!(u.samples.len(), 24_000 - 6_400);
        assert!(
            u.samples
                .windows(2)
                .all(|w| index_of(w[1]) == index_of(w[0]) + 1),
            "no gap or overlap between pre-roll and live audio"
        );
    }

    #[test]
    fn hub_capture_without_preroll_starts_at_subscription_time() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let probe = hub.subscribe().unwrap();
        let t0 = Instant::now();
        push_ramp(&feeder, &probe, t0, 0, 3_200);
        let (cap, _events) = Capture::start_from_hub(&hub, opts(30), None).expect("start");
        push_ramp(&feeder, &probe, t0, 3_200, 3_200);
        let u = cap.finish().unwrap();
        assert_eq!(index_of(u.samples[0]), 3_200);
        assert_eq!(u.samples.len(), 3_200);
    }

    #[test]
    fn hub_capture_runs_the_same_pipeline_endpointing_and_events() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let probe = hub.subscribe().unwrap();
        let t0 = Instant::now();
        // 1 s of loud tone as pre-roll "speech", then live silence: the capture must report
        // speech start, end the utterance on the silence, and trim it.
        let mut audio = tone(16_000);
        audio.extend(vec![0.0; 16_000]);
        let (cap, mut events) = {
            let end = t0 + Duration::from_secs(1);
            assert!(feeder.push_at(&audio[..16_000], end));
            let want = 50;
            let mut seen = 0;
            while seen < want {
                if probe.recv_timeout(Duration::from_secs(2)).is_some() {
                    seen += 1;
                } else {
                    panic!("hub stalled");
                }
            }
            Capture::start_from_hub_with(&hub, &opts(30), Some(t0), Energy).expect("start")
        };
        assert!(feeder.push_at(&audio[16_000..], t0 + Duration::from_secs(2)));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got = Vec::new();
        while !got.contains(&CaptureEvent::SpeechEnded) {
            assert!(Instant::now() < deadline, "no SpeechEnded: {got:?}");
            while let Ok(e) = events.try_recv() {
                got.push(e);
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            got,
            vec![CaptureEvent::SpeechStarted, CaptureEvent::SpeechEnded]
        );
        let u = cap.finish().unwrap();
        assert!(u.speech_ms >= 900, "{}", u.speech_ms);
        assert!(
            u.samples.len() < 16_000 + 16_000 / 2,
            "trimmed: {}",
            u.samples.len()
        );
        assert!(!u.silent_input);
    }

    #[test]
    fn hub_capture_reports_a_silent_input() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (cap, _events) = Capture::start_from_hub(&hub, opts(30), None).expect("start");
        assert!(feeder.push(&vec![0.0; 16_000]));
        let deadline = Instant::now() + Duration::from_secs(3);
        while cap.level() == 0.0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(100));
        let u = cap.finish().unwrap();
        assert!(
            u.silent_input,
            "a stream of exact zeros is a denied microphone"
        );
    }

    #[test]
    fn dropping_a_hub_capture_unsubscribes_and_lets_the_hub_close() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (cap, _events) = Capture::start_from_hub(&hub, opts(30), None).expect("start");
        assert_eq!(hub.subscriber_count(), 1);
        drop(cap);
        assert_eq!(hub.subscriber_count(), 0);
        let deadline = Instant::now() + Duration::from_secs(4);
        while feeder.is_open() {
            assert!(Instant::now() < deadline, "the hub never closed");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn hub_capture_ends_with_what_it_has_when_the_stream_fails() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (cap, _events) = Capture::start_from_hub(&hub, opts(30), None).expect("start");
        assert!(feeder.push(&ramp(1, 6_400)));
        thread::sleep(Duration::from_millis(100));
        feeder.fail_stream(AudioError::Device("unplugged".into()));
        let deadline = Instant::now() + Duration::from_secs(3);
        while hub.is_open() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let u = cap.finish().unwrap();
        assert_eq!(u.samples.len(), 6_400);
    }

    #[test]
    fn hub_capture_start_propagates_a_failed_open() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        feeder.fail_next_open(AudioError::PermissionDenied);
        let err = Capture::start_from_hub(&hub, opts(30), None).err().unwrap();
        assert!(matches!(err, AudioError::PermissionDenied));
    }

    // ---- voice gate -------------------------------------------------------------------

    use crate::voice::SpeakerScorer;

    /// "Another voice" is loud audio (the 0.9-amplitude tone); the "user" is the quiet tone.
    struct ByLoudness;
    impl SpeakerScorer for ByLoudness {
        fn score(&self, samples: &[f32]) -> Option<f32> {
            let loud = samples.iter().filter(|s| s.abs() > 0.35).count();
            Some(if loud * 2 > samples.len() { 0.1 } else { 0.8 })
        }
    }

    fn other(ms: usize) -> Vec<f32> {
        (0..ms * 16).map(|i| (i as f32 * 0.3).sin() * 0.9).collect()
    }

    fn user(ms: usize) -> Vec<f32> {
        (0..ms * 16).map(|i| (i as f32 * 0.3).sin() * 0.2).collect()
    }

    fn loud_samples(x: &[f32]) -> usize {
        x.iter().filter(|s| s.abs() > 0.35).count()
    }

    fn gated_opts(end_ms: u64, pause_ms: Option<u64>) -> CaptureOptions {
        CaptureOptions {
            voice: Some(VoiceGate::new(Arc::new(ByLoudness))),
            ..pause_opts(pause_ms, end_ms)
        }
    }

    fn run_gated(audio: &[f32], opts: &CaptureOptions) -> (Utterance, Vec<CaptureEvent>) {
        let mut p = Pipeline::new(16_000, opts, Energy, Arc::default()).unwrap();
        let mut events = Vec::new();
        feed(&mut p, audio, &mut events);
        let u = p.finish(&mut |e| events.push(e));
        (u, events)
    }

    fn cat(parts: &[Vec<f32>]) -> Vec<f32> {
        parts.concat()
    }

    #[test]
    fn without_a_gate_the_voice_fields_are_empty() {
        let (u, _) = run(&cat(&[silence(500), tone(16_000), silence(1000)]), 30);
        assert_eq!(u.voice, None);
        assert_eq!(u.ignored_ms, 0);
    }

    /// Records where and on how much audio it was asked to score; the user's voice.
    #[derive(Default)]
    struct Recording(std::sync::Mutex<Vec<(usize, std::thread::ThreadId)>>);
    impl SpeakerScorer for Recording {
        fn score(&self, samples: &[f32]) -> Option<f32> {
            self.0
                .lock()
                .unwrap()
                .push((samples.len(), std::thread::current().id()));
            Some(0.8)
        }
    }

    fn recorded_run(audio: &[f32]) -> (Utterance, Vec<(usize, std::thread::ThreadId)>) {
        let scorer = Arc::new(Recording::default());
        let opts = CaptureOptions {
            voice: Some(VoiceGate::new(scorer.clone())),
            ..pause_opts(Some(96), 1500)
        };
        let (u, _) = run_gated(audio, &opts);
        let calls = scorer.0.lock().unwrap().clone();
        (u, calls)
    }

    #[test]
    fn the_final_voice_check_is_made_at_the_pause_not_after_the_recording_ends() {
        let audio = cat(&[silence(500), user(2500), silence(2500)]);
        let (u, calls) = recorded_run(&audio);
        assert!(matches!(u.voice, Some(Verdict::Mine(_))), "{:?}", u.voice);
        // The whole of the speech is scored exactly once (live windows are 1.5 s at most) ...
        let whole: Vec<_> = calls
            .iter()
            .filter(|(n, _)| *n > 16 * VOICE_WINDOW_MS + 16 * 100)
            .collect();
        assert_eq!(whole.len(), 1, "{calls:?}");
        // ... and not on the thread that ends the recording.
        assert_ne!(whole[0].1, std::thread::current().id());
    }

    #[test]
    fn speech_after_the_pause_is_scored_again_at_the_end() {
        let audio = cat(&[
            silence(500),
            user(2500),
            silence(400),
            user(2500),
            silence(2500),
        ]);
        let (u, calls) = recorded_run(&audio);
        assert!(matches!(u.voice, Some(Verdict::Mine(_))), "{:?}", u.voice);
        let long = |n: usize| n > 16 * VOICE_WINDOW_MS + 16 * 100;
        // The check made at the first pause covered less speech than the final recording
        // keeps, so the final one is a second, later check over all of it.
        let whole: Vec<_> = calls.iter().filter(|(n, _)| long(*n)).collect();
        assert!(whole.len() >= 2, "{calls:?}");
        let most = whole.iter().map(|(n, _)| *n).max().unwrap();
        assert!(most >= 16 * 4800, "the last check saw both parts: {most}");
    }

    #[test]
    fn without_pauses_the_final_voice_check_runs_when_the_recording_ends() {
        let scorer = Arc::new(Recording::default());
        let opts = CaptureOptions {
            voice: Some(VoiceGate::new(scorer.clone())),
            ..pause_opts(None, 1500)
        };
        let audio = cat(&[silence(500), user(2500), silence(2500)]);
        let (u, _) = run_gated(&audio, &opts);
        assert!(matches!(u.voice, Some(Verdict::Mine(_))), "{:?}", u.voice);
        let calls = scorer.0.lock().unwrap().clone();
        let last = calls.last().expect("scored");
        assert_eq!(last.1, std::thread::current().id(), "{calls:?}");
    }

    #[test]
    fn a_short_answer_is_never_thrown_out_as_another_voice() {
        assert_eq!(
            whole_recording_verdict(Verdict::NotMine(0.11), MIN_REJECT_MS - 1),
            Verdict::Unsure(Some(0.11))
        );
        assert_eq!(
            whole_recording_verdict(Verdict::NotMine(0.11), MIN_REJECT_MS),
            Verdict::NotMine(0.11)
        );
        assert_eq!(
            whole_recording_verdict(Verdict::Mine(0.7), 800),
            Verdict::Mine(0.7)
        );
    }

    #[test]
    fn video_only_speech_never_starts_an_utterance() {
        let audio = cat(&[silence(1000), other(4000), silence(2000)]);
        let (u, events) = run_gated(&audio, &gated_opts(400, None));
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(u.speech_ms, 0);
        assert!(
            matches!(u.voice, Some(Verdict::NotMine(_))),
            "{:?}",
            u.voice
        );
        assert!(u.ignored_ms >= 2000, "{}", u.ignored_ms);
    }

    #[test]
    fn the_user_then_a_video_that_keeps_going_ends_after_the_end_silence() {
        let audio = cat(&[silence(500), user(1500), other(6000)]);
        let (u, events) = run_gated(&audio, &gated_opts(400, None));
        assert_eq!(
            events,
            vec![CaptureEvent::SpeechStarted, CaptureEvent::SpeechEnded],
            "the utterance ends although the video never stops"
        );
        assert_eq!(loud_samples(&u.samples), 0, "none of the video is kept");
        assert!(u.speech_ms >= 800 && u.speech_ms <= 2000, "{}", u.speech_ms);
        assert!(matches!(u.voice, Some(Verdict::Mine(_))), "{:?}", u.voice);
        assert!(u.ignored_ms >= 1000, "{}", u.ignored_ms);
    }

    #[test]
    fn another_voice_in_the_middle_is_cut_out() {
        let audio = cat(&[
            silence(500),
            user(1500),
            silence(1000),
            other(2500),
            silence(1000),
            user(3000),
            silence(5000),
        ]);
        let (u, events) = run_gated(&audio, &gated_opts(4000, None));
        assert_eq!(
            events,
            vec![CaptureEvent::SpeechStarted, CaptureEvent::SpeechEnded]
        );
        assert_eq!(loud_samples(&u.samples), 0);
        assert!(u.speech_ms >= 3500, "{}", u.speech_ms);
        assert!(u.ignored_ms >= 1500, "{}", u.ignored_ms);
        // The kept audio is shorter than the span it was cut from.
        assert!(u.samples.len() < 16 * (1500 + 1000 + 2500 + 1000 + 3000 + 400));
        assert!(matches!(u.voice, Some(Verdict::Mine(_))), "{:?}", u.voice);
    }

    #[test]
    fn snapshots_leave_the_other_voice_out_and_still_match_the_result() {
        let audio = cat(&[silence(500), user(1500), other(6000)]);
        let (u, events) = run_gated(&audio, &gated_opts(2000, Some(300)));
        let pauses: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                CaptureEvent::Paused { id, audio, .. } => Some((*id, audio.clone())),
                _ => None,
            })
            .collect();
        assert!(!pauses.is_empty(), "{events:?}");
        for (_, a) in &pauses {
            assert_eq!(loud_samples(a), 0, "a snapshot holds the other voice");
        }
        let (last_id, last) = pauses.last().unwrap();
        assert_eq!(u.pause_id, Some(*last_id));
        assert_eq!(&u.samples, last);
    }

    #[test]
    fn a_short_word_is_unsure_and_counts() {
        let audio = cat(&[silence(500), user(400), silence(1000)]);
        let (u, events) = run_gated(&audio, &gated_opts(400, None));
        assert_eq!(
            events,
            vec![CaptureEvent::SpeechStarted, CaptureEvent::SpeechEnded]
        );
        assert!(matches!(u.voice, Some(Verdict::Unsure(_))), "{:?}", u.voice);
        assert!(u.speech_ms > 0);
        assert_eq!(u.ignored_ms, 0);
    }

    #[test]
    fn the_user_talking_over_a_video_is_picked_up_when_the_window_is_theirs() {
        let audio = cat(&[
            silence(500),
            other(2000),
            silence(1000),
            user(3000),
            silence(1500),
        ]);
        let (u, events) = run_gated(&audio, &gated_opts(1200, None));
        assert_eq!(
            events,
            vec![CaptureEvent::SpeechStarted, CaptureEvent::SpeechEnded]
        );
        assert_eq!(loud_samples(&u.samples), 0);
        assert!(u.speech_ms >= 2500, "{}", u.speech_ms);
    }

    #[test]
    fn a_snapshot_that_held_a_later_rejected_voice_is_not_the_final_audio() {
        // A short burst of "video" is too short to judge, so a pause snapshots it; the
        // burst that follows is judged and takes the first one with it.
        let audio = cat(&[
            silence(500),
            other(600),
            silence(500),
            other(2500),
            silence(3000),
        ]);
        let (u, events) = run_gated(&audio, &gated_opts(2500, Some(300)));
        assert!(
            events.iter().any(
                |e| matches!(e, CaptureEvent::Paused { audio, .. } if loud_samples(audio) > 0)
            ),
            "{events:?}"
        );
        assert_eq!(u.pause_id, None, "the early transcript must not be reused");
        // All of it was another voice in the end.
        assert!(u.ignored_ms >= 1500, "{}", u.ignored_ms);
        assert_eq!(u.speech_ms, 0);
        assert!(
            matches!(u.voice, Some(Verdict::NotMine(_))),
            "{:?}",
            u.voice
        );
    }
}
