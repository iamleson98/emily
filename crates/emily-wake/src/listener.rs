//! [`WakeListener`]: a subscription to the shared microphone hub plus the detector, on one
//! thread.
//!
//! The microphone itself belongs to [`emily_audio::MicHub`]: this listener only subscribes to it
//! (so the hub opens the device if nobody else has) and feeds the [`Detector`] in 100 ms chunks.
//! A [`SoundGate`] skips the detector while the room is quiet (most of the day), keeping the last
//! [`PREROLL`] of audio to feed first when sound starts, so no phrase loses its beginning.
//! That is also what makes the wake-to-capture hand-off lossless: the hub keeps ~2 s of audio,
//! and [`WakeEvent::Detected::at`] is the time the phrase *ended*, so a capture can start from
//! there with [`emily_audio::Capture::start_from_hub`] without opening anything.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use emily_audio::{AudioError, MicChunk, MicHub, MicSubscription};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::detector::{CHUNK_SAMPLES, Detector, WakeLabel};
use crate::error::WakeError;
use crate::gate::{PREROLL, SoundGate};

/// Rate the hub delivers and the detector consumes.
const SAMPLE_RATE: f64 = 16_000.0;
/// Per-thread budget for joining the worker on stop.
const JOIN_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the worker waits for audio before re-checking for a stop request.
const POLL: Duration = Duration::from_millis(50);

/// Options for [`WakeListener::start`].
#[derive(Debug, Clone)]
pub struct WakeOptions {
    /// Directory holding the extracted KWS model (see [`crate::models::resolve_dir`]).
    pub model_dir: PathBuf,
    /// Wake phrase, e.g. `"hey emily"` (`assistant.wake_phrase`). The stop phrases
    /// (`emily stop`, `stop emily`, `hey emily stop`) are derived from its last word.
    pub phrase: String,
    /// `0..=1`; higher triggers more easily (`assistant.wake_sensitivity`). See
    /// [`crate::Tuning::from_sensitivity`].
    pub sensitivity: f32,
    /// The shared microphone. The input device is the hub's business.
    pub hub: MicHub,
    /// Extra wake keyword lines (`assistant.wake_extra_keywords`, as produced by
    /// [`crate::calibrate`]); appended to the built-in lines with the [`WakeLabel::Wake`] label.
    pub extra_keywords: Vec<String>,
}

/// Events emitted by a [`WakeListener`].
#[derive(Debug)]
pub enum WakeEvent {
    /// A wake or stop phrase was heard.
    Detected {
        /// The configured wake phrase.
        phrase: String,
        /// Which group of keywords matched.
        label: WakeLabel,
        /// When the *phrase ended* on the microphone clock (the model's estimate of its last
        /// piece, from the hub's chunk timestamps; the detection itself is reported a little
        /// later). Pass it to [`emily_audio::Capture::start_from_hub`] as `preroll_from`.
        at: Instant,
    },
    /// A non-fatal or late failure. A denied microphone ([`WakeError::is_permission`], the
    /// all-zero stream macOS delivers) is reported at most once per hub open. After an error
    /// that closed the stream (the device vanished) the listener has stopped: start a new one.
    Error(WakeError),
}

/// A running wake-word detector. `Send + Sync`.
///
/// Dropping the listener (or calling [`WakeListener::stop`]) unsubscribes from the hub; the hub
/// closes the microphone about a second later if nothing else uses it.
pub struct WakeListener {
    suppressed: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    /// Samples the detector has processed (the gate skips the rest).
    fed: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl WakeListener {
    /// Subscribe to the hub and start the detector on its own thread.
    ///
    /// Fails with [`WakeError::ModelMissing`] if the model is not downloaded,
    /// [`WakeError::BadPhrase`] if the phrase cannot be spelled with the model's vocabulary, or
    /// an [`WakeError::Audio`] (permission denied, no input device, ...) if the hub cannot open
    /// the microphone. Takes tens of milliseconds (model load); waits at most 3 s for the audio
    /// device.
    pub fn start(
        opts: WakeOptions,
    ) -> Result<(WakeListener, UnboundedReceiver<WakeEvent>), WakeError> {
        let detector = Detector::with_extra(
            &opts.model_dir,
            &opts.phrase,
            opts.sensitivity,
            &opts.extra_keywords,
        )?;
        let sub = opts.hub.subscribe()?;
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let suppressed = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let fed = Arc::new(AtomicU64::new(0));
        let worker = Worker::new(
            sub,
            detector,
            event_tx,
            Arc::clone(&suppressed),
            Arc::clone(&stopped),
            Arc::clone(&fed),
        );
        let handle = thread::Builder::new()
            .name("emily-wake-detect".into())
            .spawn(move || worker.run())
            .map_err(|e| WakeError::Thread(e.to_string()))?;
        tracing::debug!(phrase = %opts.phrase, "wake listener started");
        Ok((
            WakeListener {
                suppressed,
                stopped,
                fed,
                worker: Some(handle),
            },
            event_rx,
        ))
    }

    /// Temporarily ignore detections (the subscription stays); used while Emily is listening to
    /// the user. While suppressed the detector does no work, and detection restarts from a clean
    /// stream when suppression ends.
    pub fn set_suppressed(&self, suppressed: bool) {
        self.suppressed.store(suppressed, Ordering::Release);
    }

    /// How many samples the detector has processed so far. The gate skips quiet audio, so on
    /// a quiet microphone this stays far below the samples delivered.
    pub fn samples_processed(&self) -> u64 {
        self.fed.load(Ordering::Relaxed)
    }

    /// Stop and unsubscribe (also done on drop). Returns within about a second even if the
    /// worker wedges; a stuck thread is detached with an error log.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(h) = self.worker.take() {
            join_timeout(h, JOIN_TIMEOUT);
        }
    }
}

impl Drop for WakeListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Join `handle`, giving up (and detaching it, with an error log) after `timeout`.
fn join_timeout(handle: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            tracing::error!(?timeout, "wake detector did not stop in time; detaching it");
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    if handle.join().is_err() {
        tracing::error!("wake detector thread panicked");
    }
}

struct Worker {
    sub: MicSubscription,
    detector: Detector,
    events: UnboundedSender<WakeEvent>,
    suppressed: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    was_suppressed: bool,
    /// Audio not yet fed to the detector (always shorter than one chunk between calls).
    pending: Vec<f32>,
    /// Capture time of the newest sample in `pending`.
    newest_end: Option<Instant>,
    /// The hub open for which a permission problem was already reported.
    permission_reported_for: Option<u64>,
    /// Whether the room is loud enough for the detector to listen.
    gate: SoundGate,
    /// Whether the detector heard the previous chunk.
    listening: bool,
    /// The latest audio the gate skipped (about [`PREROLL`]), oldest first.
    preroll: VecDeque<MicChunk>,
    preroll_samples: usize,
    /// Samples fed to the detector (shared with [`WakeListener::samples_processed`]).
    fed: Arc<AtomicU64>,
}

impl Worker {
    fn new(
        sub: MicSubscription,
        detector: Detector,
        events: UnboundedSender<WakeEvent>,
        suppressed: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
        fed: Arc<AtomicU64>,
    ) -> Self {
        Self {
            sub,
            detector,
            events,
            suppressed,
            stopped,
            was_suppressed: false,
            pending: Vec::with_capacity(CHUNK_SAMPLES * 2),
            newest_end: None,
            permission_reported_for: None,
            gate: SoundGate::default(),
            listening: false,
            preroll: VecDeque::new(),
            preroll_samples: 0,
            fed,
        }
    }

    fn run(mut self) {
        loop {
            match self.sub.recv_timeout(POLL) {
                Some(chunk) => self.handle(&chunk),
                None if self.sub.is_closed() => {
                    let err = self.sub.close_error().unwrap_or_else(|| {
                        AudioError::Device("the microphone stream closed".into())
                    });
                    let _ = self.events.send(WakeEvent::Error(err.into()));
                    return;
                }
                None => {}
            }
            self.check_permission();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
        }
    }

    /// macOS delivers a denied microphone as digital silence: tell the app once per hub open.
    fn check_permission(&mut self) {
        let hub = self.sub.hub();
        if !hub.silent_input() {
            return;
        }
        let open = hub.open_count();
        if self.permission_reported_for == Some(open) {
            return;
        }
        self.permission_reported_for = Some(open);
        let _ = self
            .events
            .send(WakeEvent::Error(AudioError::PermissionDenied.into()));
    }

    /// Process one hub chunk.
    fn handle(&mut self, chunk: &MicChunk) {
        let suppressed = self.suppressed.load(Ordering::Acquire);
        if self.was_suppressed && !suppressed {
            // Resume from a clean stream so stale audio cannot complete a phrase.
            self.detector.reset();
            self.pending.clear();
        }
        self.was_suppressed = suppressed;
        if suppressed {
            self.pending.clear();
            self.clear_preroll();
            self.listening = false;
            return;
        }
        let open = self.gate.update(&chunk.samples);
        if open && !self.listening {
            // Sound started: listen from a clean stream, beginning with the audio just before it.
            self.detector.reset();
            self.pending.clear();
            for skipped in std::mem::take(&mut self.preroll) {
                self.feed(&skipped);
            }
            self.preroll_samples = 0;
        }
        self.listening = open;
        if open {
            self.feed(chunk);
        } else {
            self.keep(chunk);
        }
    }

    /// Remember a chunk the gate skipped, keeping only the latest [`PREROLL`].
    fn keep(&mut self, chunk: &MicChunk) {
        self.preroll_samples += chunk.samples.len();
        self.preroll.push_back(chunk.clone());
        let limit = (PREROLL.as_secs_f64() * SAMPLE_RATE) as usize;
        while let Some(front) = self.preroll.front() {
            if self.preroll_samples - front.samples.len() < limit {
                break;
            }
            self.preroll_samples -= front.samples.len();
            self.preroll.pop_front();
        }
    }

    fn clear_preroll(&mut self) {
        self.preroll.clear();
        self.preroll_samples = 0;
    }

    /// Run one chunk through the detector (in [`CHUNK_SAMPLES`] pieces) and report detections.
    fn feed(&mut self, chunk: &MicChunk) {
        self.pending.extend_from_slice(&chunk.samples);
        self.newest_end = Some(chunk.end);
        while self.pending.len() >= CHUNK_SAMPLES {
            let chunk_end = self.chunk_end();
            if let Some(d) = self.detector.accept(&self.pending[..CHUNK_SAMPLES]) {
                // The detection waits for a trailing blank after the phrase; report when the
                // phrase itself ended.
                let ago = Duration::from_secs_f32((d.at_secs - d.end_secs).max(0.0));
                let at = chunk_end.checked_sub(ago).unwrap_or(chunk_end);
                let _ = self.events.send(WakeEvent::Detected {
                    phrase: d.phrase,
                    label: d.label,
                    at,
                });
            }
            self.pending.drain(..CHUNK_SAMPLES);
            self.fed.fetch_add(CHUNK_SAMPLES as u64, Ordering::Relaxed);
        }
    }

    /// Capture time of the end of the first `CHUNK_SAMPLES` of `pending`.
    fn chunk_end(&self) -> Instant {
        let newest = self.newest_end.unwrap_or_else(Instant::now);
        let behind =
            Duration::from_secs_f64((self.pending.len() - CHUNK_SAMPLES) as f64 / SAMPLE_RATE);
        newest.checked_sub(behind).unwrap_or(newest)
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<WakeListener>();
};

#[cfg(test)]
mod tests {
    use emily_audio::MicFeeder;

    use super::*;
    use crate::testutil::{model_dir, synth};

    fn opts(model: &std::path::Path, hub: &MicHub) -> WakeOptions {
        WakeOptions {
            model_dir: model.to_path_buf(),
            phrase: "hey emily".into(),
            sensitivity: 0.5,
            hub: hub.clone(),
            extra_keywords: Vec::new(),
        }
    }

    /// Push `clip` (16 kHz) as the microphone would deliver it, in 100 ms blocks stamped as if
    /// sample 0 was captured at `t0`; returns the timestamp of the end of the clip.
    fn feed(feeder: &MicFeeder, clip: &[f32], t0: Instant, from_sample: usize) -> usize {
        let mut pos = from_sample;
        for block in clip.chunks(1_600) {
            pos += block.len();
            let end = t0 + Duration::from_secs_f64(pos as f64 / 16_000.0);
            assert!(feeder.push_at(block, end), "hub is not open");
        }
        pos
    }

    /// Exact digital silence (what a denied microphone delivers).
    fn silence(secs: f32) -> Vec<f32> {
        vec![0.0; (secs * 16_000.0) as usize]
    }

    /// A quiet live microphone: low-level noise, never exactly zero.
    fn quiet(secs: f32) -> Vec<f32> {
        (0..(secs * 16_000.0) as usize)
            .map(|i| ((i * 7919) % 17) as f32 * 1e-5 - 8e-5)
            .collect()
    }

    /// Wait for the next event (the worker runs concurrently with the feeder).
    async fn next(events: &mut UnboundedReceiver<WakeEvent>, secs: u64) -> Option<WakeEvent> {
        tokio::time::timeout(Duration::from_secs(secs), events.recv())
            .await
            .ok()
            .flatten()
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
    }

    /// The listener must be done with `clip` before the next step: feed trailing silence and
    /// give the worker time to drain.
    fn settle() {
        thread::sleep(Duration::from_millis(300));
    }

    #[test]
    fn wake_phrase_is_detected_through_the_hub_with_the_phrase_end_time() {
        let Some(model) = model_dir() else { return };
        let Some(speech) = synth("Karen", "Hey Emily.") else {
            return;
        };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("start");

        let t0 = Instant::now();
        let mut clip = quiet(1.0);
        let voice_start = clip.len();
        clip.extend(&speech);
        let voice_end = clip.len();
        clip.extend(quiet(1.5));
        feed(&feeder, &clip, t0, 0);

        let ev = rt().block_on(next(&mut events, 5)).expect("an event");
        let WakeEvent::Detected { phrase, label, at } = ev else {
            panic!("{ev:?}");
        };
        assert_eq!(phrase, "hey emily");
        assert_eq!(label, WakeLabel::Wake);
        // `at` is when the phrase ended, not when the detection was reported: within a few
        // hundred ms of the true end of the voice, and always before the end of the audio fed.
        let secs = |i: usize| t0 + Duration::from_secs_f64(i as f64 / 16_000.0);
        let end = secs(voice_end);
        let off = if at > end { at - end } else { end - at };
        assert!(
            off < Duration::from_millis(500),
            "phrase end estimated {off:?} away from the voice end (voice {:?}..{:?})",
            secs(voice_start).duration_since(t0),
            end.duration_since(t0)
        );
        // The hub can hand a capture the audio from there on.
        assert!(!hub.preroll_since(at).is_empty());
        listener.stop();
    }

    #[test]
    fn a_quiet_microphone_never_runs_the_detector() {
        let Some(model) = model_dir() else { return };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("start");
        feed(&feeder, &quiet(10.0), Instant::now(), 0);
        settle();
        assert_eq!(listener.samples_processed(), 0, "10 s of a quiet room");
        assert!(rt().block_on(next(&mut events, 1)).is_none());
        listener.stop();
    }

    /// The gate may skip quiet audio but must never cost a detection: at every level at which
    /// the detector alone hears the phrase, the gated listener hears it too, even after a long
    /// silence (the phrase start comes from the pre-roll).
    #[test]
    fn the_gate_never_loses_a_phrase_the_detector_would_hear() {
        let Some(model) = model_dir() else { return };
        let Some(speech) = synth("Karen", "Hey Emily.") else {
            return;
        };
        for gain in [1.0f32, 0.3, 0.1, 0.03] {
            let voice: Vec<f32> = speech.iter().map(|s| s * gain).collect();
            let mut bare = Detector::new(&model, "hey emily", 0.5).expect("detector");
            let heard_bare = !bare.scan(&voice).is_empty();

            let (hub, feeder) = MicHub::with_feeder(16_000);
            let (listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("start");
            let mut clip = quiet(8.0);
            clip.extend(&voice);
            clip.extend(quiet(2.0));
            let total = clip.len() as u64;
            feed(&feeder, &clip, Instant::now(), 0);
            let heard_gated = matches!(
                rt().block_on(next(&mut events, 5)),
                Some(WakeEvent::Detected {
                    label: WakeLabel::Wake,
                    ..
                })
            );
            settle();
            let processed = listener.samples_processed();
            println!(
                "gain {gain}: bare {heard_bare}, gated {heard_gated}, processed {processed}/{total}"
            );
            assert!(
                heard_gated || !heard_bare,
                "gain {gain}: the gate lost the phrase"
            );
            assert!(
                processed < total / 2,
                "gain {gain}: the silence was skipped"
            );
            listener.stop();
        }
    }

    #[test]
    fn stop_phrases_carry_the_stop_label() {
        let Some(model) = model_dir() else { return };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("start");
        let rt = rt();
        let mut pos = 0;
        let t0 = Instant::now();
        let mut stops = 0;
        let mut tried = 0;
        for text in ["Emily stop.", "Stop Emily."] {
            let Some(speech) = synth("Samantha", text) else {
                continue;
            };
            tried += 1;
            let mut clip = quiet(1.0);
            clip.extend(&speech);
            clip.extend(quiet(2.5));
            pos = feed(&feeder, &clip, t0, pos);
            settle();
            while let Some(ev) = rt.block_on(next(&mut events, 1)) {
                if let WakeEvent::Detected { label, .. } = ev {
                    println!("{text}: {label:?}");
                    if label == WakeLabel::Stop {
                        stops += 1;
                        break;
                    }
                }
            }
        }
        assert_eq!(stops, tried, "every stop phrase must be heard as Stop");
        listener.stop();
    }

    #[test]
    fn suppression_is_honoured_and_detection_resumes_cleanly() {
        let Some(model) = model_dir() else { return };
        let Some(speech) = synth("Karen", "Hey Emily, what time is it?") else {
            return;
        };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("start");
        let rt = rt();
        let t0 = Instant::now();
        let mut clip = quiet(0.5);
        clip.extend(&speech);
        clip.extend(quiet(2.0));

        let mut pos = feed(&feeder, &clip, t0, 0);
        assert!(matches!(
            rt.block_on(next(&mut events, 5)),
            Some(WakeEvent::Detected {
                label: WakeLabel::Wake,
                ..
            })
        ));
        settle();

        listener.set_suppressed(true);
        thread::sleep(Duration::from_millis(100));
        pos = feed(&feeder, &clip, t0, pos);
        settle();
        assert!(rt.block_on(next(&mut events, 1)).is_none(), "suppressed");

        listener.set_suppressed(false);
        thread::sleep(Duration::from_millis(100));
        feed(&feeder, &clip, t0, pos);
        assert!(matches!(
            rt.block_on(next(&mut events, 5)),
            Some(WakeEvent::Detected { .. })
        ));
        listener.stop();
    }

    #[test]
    fn extra_keywords_are_used_by_the_listener() {
        let Some(model) = model_dir() else { return };
        let Some(speech) = synth("Kathy", "Hey Emily.") else {
            return;
        };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let t0 = Instant::now();
        let mut clip = quiet(1.0);
        clip.extend(&speech);
        clip.extend(quiet(1.5));
        let lines = crate::calibrate(std::slice::from_ref(&speech), &model, "hey emily")
            .expect("calibrate");
        if lines.is_empty() {
            eprintln!("SKIP: nothing to calibrate for this voice");
            return;
        }
        let mut o = opts(&model, &hub);
        o.extra_keywords = lines;
        let (listener, mut events) = WakeListener::start(o).expect("start");
        feed(&feeder, &clip, t0, 0);
        assert!(matches!(
            rt().block_on(next(&mut events, 5)),
            Some(WakeEvent::Detected {
                label: WakeLabel::Wake,
                ..
            })
        ));
        listener.stop();
    }

    #[test]
    fn a_silent_microphone_is_reported_once_per_hub_open() {
        let Some(model) = model_dir() else { return };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("start");
        let rt = rt();
        // 3 s of exact zeros, in pieces: macOS's denied-microphone signature.
        let mut pos = 0;
        let t0 = Instant::now();
        for _ in 0..6 {
            pos = feed(&feeder, &silence(0.5), t0, pos);
            thread::sleep(Duration::from_millis(60));
        }
        let first = rt
            .block_on(next(&mut events, 3))
            .expect("a permission error");
        assert!(
            matches!(&first, WakeEvent::Error(e) if e.is_permission()),
            "{first:?}"
        );
        thread::sleep(Duration::from_millis(300));
        assert!(
            rt.block_on(next(&mut events, 1)).is_none(),
            "no repeats while the same open stays silent"
        );

        // A new hub open is reported again.
        listener.stop();
        for _ in 0..80 {
            if !hub.is_open() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let (listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("restart");
        let mut pos = 0;
        let t1 = Instant::now();
        for _ in 0..6 {
            pos = feed(&feeder, &silence(0.5), t1, pos);
            thread::sleep(Duration::from_millis(60));
        }
        let again = rt.block_on(next(&mut events, 3)).expect("reported again");
        assert!(
            matches!(&again, WakeEvent::Error(e) if e.is_permission()),
            "{again:?}"
        );
        listener.stop();
    }

    #[test]
    fn live_audio_clears_the_silent_flag_and_raises_no_error() {
        let Some(model) = model_dir() else { return };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("start");
        let noise: Vec<f32> = (0..16_000)
            .map(|i| ((i * 7) % 13) as f32 * 1e-3 - 0.006)
            .collect();
        feed(&feeder, &noise, Instant::now(), 0);
        settle();
        assert!(rt().block_on(next(&mut events, 1)).is_none());
        listener.stop();
    }

    #[test]
    fn a_failed_stream_is_reported_and_the_listener_ends() {
        let Some(model) = model_dir() else { return };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (_listener, mut events) = WakeListener::start(opts(&model, &hub)).expect("start");
        feeder.fail_stream(AudioError::Device("unplugged".into()));
        let ev = rt().block_on(next(&mut events, 3)).expect("an error");
        assert!(
            matches!(&ev, WakeEvent::Error(WakeError::Audio(AudioError::Device(m))) if m == "unplugged"),
            "{ev:?}"
        );
    }

    #[test]
    fn stopping_releases_the_hub() {
        let Some(model) = model_dir() else { return };
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let (listener, _events) = WakeListener::start(opts(&model, &hub)).expect("start");
        assert!(hub.is_open());
        let t = Instant::now();
        listener.stop();
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert_eq!(hub.subscriber_count(), 0);
        for _ in 0..80 {
            if !feeder.is_open() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("the hub never closed");
    }

    #[test]
    fn start_reports_a_missing_model_a_bad_phrase_and_a_failed_open() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let dir = tempfile::tempdir().expect("tempdir");
        let err = WakeListener::start(opts(dir.path(), &hub))
            .err()
            .expect("missing model");
        assert!(matches!(err, WakeError::ModelMissing { .. }), "{err}");
        assert!(err.to_string().contains("emily models download kws-en"));
        assert!(
            !hub.is_open(),
            "a missing model must not open the microphone"
        );

        let Some(model) = model_dir() else { return };
        let mut o = opts(&model, &hub);
        o.phrase = "  ,, ".into();
        let err = WakeListener::start(o).err().expect("bad phrase");
        assert!(matches!(err, WakeError::BadPhrase(_)), "{err}");
        assert!(!hub.is_open());

        feeder.fail_next_open(AudioError::PermissionDenied);
        let err = WakeListener::start(opts(&model, &hub))
            .err()
            .expect("permission");
        assert!(err.is_permission(), "{err}");
    }
}
