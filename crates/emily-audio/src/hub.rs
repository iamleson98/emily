//! The shared microphone hub.
//!
//! One input stream serves every consumer in the process (the always-on wake-word listener, a
//! conversation capture, calibration, ...). It is opened when the first consumer subscribes and
//! closed about a second after the last one leaves, so the "microphone in use" indicator is on
//! only while something needs the microphone, and a consumer that starts right after another
//! (wake word, then capture) never pays for a device open.
//!
//! Threads and data flow:
//!
//! * the **stream thread** (see [`crate::source`]) owns the `!Send` cpal stream; its realtime
//!   callback downmixes into ~20 ms chunks of recycled buffers and never allocates or blocks;
//! * the **pump thread** resamples to 16 kHz, re-chunks to fixed [`CHUNK_SAMPLES`] (20 ms),
//!   timestamps every chunk, appends it to a ~2 s ring buffer and broadcasts it to the
//!   subscribers through bounded channels. A subscriber that does not keep up loses chunks
//!   (with a rate-limited warning); nobody ever blocks the audio path.
//!
//! The ring buffer is what makes the wake-word hand-off lossless: speech that began before the
//! wake word was recognised is still in it, so a capture can start from "the end of the wake
//! phrase" with [`MicHub::preroll_since`] instead of from whenever its own stream finished
//! opening.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use crate::STT_SAMPLE_RATE;
use crate::echo::EchoLink;
use crate::error::AudioError;
use crate::probe::ZeroProbe;
use crate::resample::StreamResampler;
use crate::source::{
    CpalSource, DeviceSelection, Failure, InputSource, InputStream, POOL, RawChunk, join_timeout,
    lock,
};

/// Samples per [`MicChunk`] (20 ms at 16 kHz).
pub const CHUNK_SAMPLES: usize = 320;
/// How much history the ring buffer keeps (~2 s).
const RING_SAMPLES: usize = 2 * STT_SAMPLE_RATE as usize;
/// Chunks a subscriber may have queued (~10 s) before it starts losing audio.
const SUBSCRIBER_QUEUE: usize = 512;
/// The stream stays open this long after the last subscriber leaves.
const CLOSE_GRACE: Duration = Duration::from_secs(1);
/// No audio for this long on an open stream means the device is gone or wedged.
const STALL_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the pump wakes up to check for stop requests, failures and idleness.
const POLL: Duration = Duration::from_millis(50);
/// Minimum interval between "subscriber lost audio" warnings (per subscriber).
const DROP_LOG_EVERY: Duration = Duration::from_secs(5);
/// Timeout for joining the pump thread when closing.
const PUMP_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// A fixed-size block of 16 kHz mono audio with the time it ended.
#[derive(Debug, Clone)]
pub struct MicChunk {
    /// [`CHUNK_SAMPLES`] samples (shared between all subscribers; cloning is cheap).
    pub samples: Arc<[f32]>,
    /// When the last sample of the chunk was captured (on the monotonic clock). The chunk's
    /// first sample is `samples.len() / 16000` s earlier.
    pub end: Instant,
}

impl MicChunk {
    /// When the first sample of the chunk was captured.
    pub fn start(&self) -> Instant {
        self.end
            .checked_sub(samples_to_duration(self.samples.len()))
            .unwrap_or(self.end)
    }
}

fn samples_to_duration(n: usize) -> Duration {
    Duration::from_secs_f64(n as f64 / f64::from(STT_SAMPLE_RATE))
}

/// Timing knobs (shortened in tests).
#[derive(Debug, Clone, Copy)]
pub(crate) struct HubTimings {
    pub close_grace: Duration,
    pub stall_timeout: Duration,
}

impl Default for HubTimings {
    fn default() -> Self {
        Self {
            close_grace: CLOSE_GRACE,
            stall_timeout: STALL_TIMEOUT,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Core: subscribers + ring buffer (shared with the pump thread)
// ---------------------------------------------------------------------------------------

/// Per-subscriber state visible to the [`MicSubscription`] handle.
struct SubShared {
    closed: AtomicBool,
    error: Mutex<Option<AudioError>>,
}

struct Sub {
    id: u64,
    tx: SyncSender<MicChunk>,
    shared: Arc<SubShared>,
    /// Chunks dropped since the last warning.
    dropped: u64,
    last_warned: Option<Instant>,
}

#[derive(Default)]
struct CoreState {
    subs: Vec<Sub>,
    ring: VecDeque<MicChunk>,
    ring_samples: usize,
}

#[derive(Default)]
struct Core {
    state: Mutex<CoreState>,
    /// The first ~500 ms of the stream were exact zeros (macOS's way of denying the mic).
    silent: AtomicBool,
    open: AtomicBool,
    /// Incremented every time the stream is opened.
    generation: AtomicU64,
    next_sub: AtomicU64,
    /// Chunks published since creation (diagnostics and tests).
    published: AtomicU64,
    subscriber_count: AtomicUsize,
}

impl Core {
    /// Append `chunk` to the ring and fan it out. Never blocks.
    fn publish(&self, chunk: &MicChunk) {
        let mut st = lock(&self.state);
        st.ring_samples += chunk.samples.len();
        st.ring.push_back(chunk.clone());
        while st.ring_samples > RING_SAMPLES && st.ring.len() > 1 {
            if let Some(old) = st.ring.pop_front() {
                st.ring_samples -= old.samples.len();
            }
        }
        st.subs
            .retain_mut(|sub| match sub.tx.try_send(chunk.clone()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    sub.dropped += 1;
                    if sub
                        .last_warned
                        .is_none_or(|t| t.elapsed() >= DROP_LOG_EVERY)
                    {
                        tracing::warn!(
                            subscriber = sub.id,
                            dropped_chunks = sub.dropped,
                            "microphone subscriber is not keeping up; dropping audio for it"
                        );
                        sub.dropped = 0;
                        sub.last_warned = Some(Instant::now());
                    }
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            });
        self.subscriber_count
            .store(st.subs.len(), Ordering::Release);
        drop(st);
        self.published.fetch_add(1, Ordering::Release);
    }

    /// Register a subscriber; with `preroll_since`, atomically snapshot the ring so the returned
    /// samples and the subscriber's queue neither overlap nor leave a gap.
    fn add_subscriber(
        &self,
        preroll_since: Option<Instant>,
    ) -> (u64, Receiver<MicChunk>, Arc<SubShared>, Vec<f32>) {
        let id = self.next_sub.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_QUEUE);
        let shared = Arc::new(SubShared {
            closed: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        let mut st = lock(&self.state);
        let preroll = preroll_since.map_or_else(Vec::new, |t| preroll_from(&st.ring, t));
        st.subs.push(Sub {
            id,
            tx,
            shared: Arc::clone(&shared),
            dropped: 0,
            last_warned: None,
        });
        self.subscriber_count
            .store(st.subs.len(), Ordering::Release);
        (id, rx, shared, preroll)
    }

    fn remove_subscriber(&self, id: u64) {
        let mut st = lock(&self.state);
        st.subs.retain(|s| s.id != id);
        self.subscriber_count
            .store(st.subs.len(), Ordering::Release);
    }

    fn preroll(&self, since: Instant) -> Vec<f32> {
        preroll_from(&lock(&self.state).ring, since)
    }

    fn subscribers(&self) -> usize {
        self.subscriber_count.load(Ordering::Acquire)
    }

    /// A new stream is about to start: the ring would otherwise splice two timelines (unless
    /// `keep_ring`: a switch between the plain and the echo-cancelled microphone, where the
    /// history stays useful and a short gap in it is harmless).
    fn begin_run(&self, keep_ring: bool) {
        if !keep_ring {
            let mut st = lock(&self.state);
            st.ring.clear();
            st.ring_samples = 0;
        }
        self.silent.store(false, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.open.store(true, Ordering::Release);
    }

    /// The stream ended without failure (idle close, or being replaced).
    fn end_run(&self) {
        self.end_run_keep_ring();
        let mut st = lock(&self.state);
        st.ring.clear();
        st.ring_samples = 0;
    }

    /// The stream is being swapped for another one that continues the same timeline.
    fn end_run_keep_ring(&self) {
        self.open.store(false, Ordering::Release);
    }

    /// The stream failed: close every subscription (their queues drain, then disconnect).
    fn fail_all(&self, err: &AudioError) {
        self.end_run();
        let mut st = lock(&self.state);
        for sub in st.subs.drain(..) {
            *lock(&sub.shared.error) = Some(clone_error(err));
            sub.shared.closed.store(true, Ordering::Release);
        }
        self.subscriber_count.store(0, Ordering::Release);
    }
}

/// `AudioError` cannot derive `Clone` (it wraps `hound::Error`); the stream errors we hand to
/// subscribers are the simple variants.
fn clone_error(e: &AudioError) -> AudioError {
    match e {
        AudioError::PermissionDenied => AudioError::PermissionDenied,
        AudioError::NoInputDevice => AudioError::NoInputDevice,
        AudioError::NoOutputDevice => AudioError::NoOutputDevice,
        AudioError::Device(m) => AudioError::Device(m.clone()),
        other => AudioError::Device(other.to_string()),
    }
}

/// The samples of `ring` captured at or after `since` (partial first chunk trimmed to the
/// sample).
fn preroll_from(ring: &VecDeque<MicChunk>, since: Instant) -> Vec<f32> {
    let mut out = Vec::new();
    for chunk in ring {
        if chunk.end <= since {
            continue;
        }
        let start = chunk.start();
        if start >= since {
            out.extend_from_slice(&chunk.samples);
        } else {
            let skip = (since.duration_since(start).as_secs_f64() * f64::from(STT_SAMPLE_RATE))
                .round() as usize;
            out.extend_from_slice(&chunk.samples[skip.min(chunk.samples.len())..]);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Hub
// ---------------------------------------------------------------------------------------

/// A running stream: stopped when shut down or dropped.
struct Run {
    id: u64,
    stop: Arc<AtomicBool>,
    /// Dropping it stops the stream and releases the device.
    guard: Option<Box<dyn Send + Sync>>,
    pump: Option<JoinHandle<()>>,
    pump_thread: ThreadId,
    /// What the stream was opened for (to tell when a config change makes it stale).
    selection: DeviceSelection,
    bluetooth: bool,
    avoided_bluetooth: bool,
    /// The stream is the echo-cancelling one (playback goes through it while it runs).
    duplex: bool,
    link: EchoLink,
}

impl Run {
    /// Stop the stream and the pump. Safe to call from the pump thread itself (it is then left
    /// to exit by itself).
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.guard.take());
        if self.duplex {
            self.link.deactivate();
        }
        if let Some(h) = self.pump.take()
            && thread::current().id() != self.pump_thread
        {
            join_timeout(h, PUMP_JOIN_TIMEOUT, "microphone hub pump");
        }
    }

    /// Would reopening with `cfg` use a different device than this stream does?
    fn is_stale(&self, cfg: &DeviceSelection) -> bool {
        if self.selection.device != cfg.device {
            return true;
        }
        if self.selection.avoid_bluetooth == cfg.avoid_bluetooth {
            return false;
        }
        if cfg.avoid_bluetooth {
            self.bluetooth
        } else {
            self.avoided_bluetooth
        }
    }
}

struct Inner {
    source: Arc<dyn InputSource>,
    /// The echo-cancelling source (macOS voice-processing unit), if this platform has one.
    duplex: Option<Arc<dyn InputSource>>,
    link: EchoLink,
    /// The hub was asked to use the echo-cancelling source while a conversation lasts.
    want_duplex: AtomicBool,
    timings: HubTimings,
    cfg: Mutex<DeviceSelection>,
    /// `Some` while a stream is open. Held across open/close so those serialize; always taken
    /// before `cfg` and `core.state`.
    lifecycle: Mutex<Option<Run>>,
    core: Arc<Core>,
    next_run: AtomicU64,
    bluetooth_logged: AtomicBool,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let run = self
            .lifecycle
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(run) = run {
            run.shutdown();
        }
        self.core.end_run();
    }
}

impl Inner {
    /// Open the stream and start the pump. Called with the lifecycle lock held.
    fn start_run(self: &Arc<Self>, keep_ring: bool) -> Result<Run, AudioError> {
        let selection = lock(&self.cfg).clone();
        let (input, duplex) = self.open_input(&selection)?;
        if input.avoided_bluetooth && !self.bluetooth_logged.swap(true, Ordering::Relaxed) {
            tracing::info!(
                device = %input.device,
                "the selected input is Bluetooth; using another microphone for the wake word to \
                 avoid switching the headphones to the low-quality hands-free profile"
            );
        }
        let resampler = StreamResampler::new(input.rate, STT_SAMPLE_RATE)?;
        let id = self.next_run.fetch_add(1, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let InputStream {
            rate,
            device,
            bluetooth,
            avoided_bluetooth,
            rx,
            free_tx,
            overruns,
            failure,
            guard,
        } = input;
        let pump = Pump {
            core: Arc::clone(&self.core),
            hub: Arc::downgrade(self),
            run_id: id,
            stop: Arc::clone(&stop),
            timings: self.timings,
            rx,
            free_tx,
            overruns,
            failure,
            resampler,
            ratio: f64::from(STT_SAMPLE_RATE) / f64::from(rate),
            rate,
            // The voice-processing unit may start with exact zeros while it adapts, and
            // microphone permission was already proven by the plain stream before it.
            probe: (!duplex).then(|| ZeroProbe::new(rate)),
            in_frames: 0,
            last_in_end: Instant::now(),
            out_total: 0,
            acc: Vec::with_capacity(CHUNK_SAMPLES * 4),
            last_end: None,
            idle_since: None,
            last_data: Instant::now(),
            logged_overruns: 0,
            last_overrun_check: Instant::now(),
        };
        self.core.begin_run(keep_ring);
        let handle = thread::Builder::new()
            .name("emily-mic-hub".into())
            .spawn(move || pump.run())
            .map_err(|e| {
                self.core.end_run();
                AudioError::Thread(e.to_string())
            })?;
        tracing::debug!(sample_rate = rate, %device, duplex, "microphone hub opened");
        if duplex {
            // Playback may go through the stream from now on.
            self.link.activate();
            tracing::info!(
                "echo cancellation is on: the microphone and the speaker share one unit"
            );
        }
        Ok(Run {
            id,
            stop,
            guard: Some(guard),
            pump_thread: handle.thread().id(),
            pump: Some(handle),
            selection,
            bluetooth,
            avoided_bluetooth,
            duplex,
            link: self.link.clone(),
        })
    }

    /// Should the next stream be the echo-cancelling one?
    fn effective_duplex(&self, cfg: &DeviceSelection) -> bool {
        self.duplex.is_some()
            && self.want_duplex.load(Ordering::Acquire)
            && !self.link.is_disabled()
            // The unit binds to the default devices.
            && cfg.device.is_none()
    }

    /// Open the input: the echo-cancelling one when wanted (falling back to the plain one,
    /// with a warning, when it cannot be opened), else the plain one.
    fn open_input(&self, selection: &DeviceSelection) -> Result<(InputStream, bool), AudioError> {
        if self.effective_duplex(selection)
            && let Some(duplex) = &self.duplex
        {
            match duplex.open(selection) {
                Ok(input) => return Ok((input, true)),
                Err(e) => {
                    self.link.set_disabled(true);
                    tracing::warn!(
                        error = %e,
                        "echo cancellation is not available; talking over Emily will not work \
                         in this conversation"
                    );
                }
            }
        }
        self.source.open(selection).map(|input| (input, false))
    }

    /// Reopen the stream if the current config would pick a different device, or the other
    /// kind of stream (plain or echo-cancelling).
    fn reopen_if_stale(self: &Arc<Self>) {
        let mut lc = lock(&self.lifecycle);
        let cfg = lock(&self.cfg).clone();
        let Some(run) = lc.as_ref() else {
            return;
        };
        let device_stale = run.is_stale(&cfg);
        let duplex_stale = run.duplex != self.effective_duplex(&cfg);
        if !device_stale && !duplex_stale {
            return;
        }
        if let Some(old) = lc.take() {
            old.shutdown();
        }
        // Between the plain and the echo-cancelling microphone the history is kept.
        let keep_ring = !device_stale;
        if keep_ring {
            self.core.end_run_keep_ring();
        } else {
            self.core.end_run();
        }
        match self.start_run(keep_ring) {
            Ok(run) => *lc = Some(run),
            Err(e) => {
                tracing::warn!(error = %e, "could not reopen the microphone after a settings change");
                self.core.fail_all(&e);
            }
        }
    }

    /// Pump callback: close the stream if it is still idle. `false` if someone subscribed in
    /// the meantime (or this run is no longer current).
    fn close_if_idle(&self, run_id: u64) -> bool {
        let mut lc = lock(&self.lifecycle);
        if lc.as_ref().is_none_or(|r| r.id != run_id) || self.core.subscribers() > 0 {
            return false;
        }
        if let Some(run) = lc.take() {
            run.shutdown();
        }
        self.core.end_run();
        tracing::debug!("microphone hub closed (no subscribers)");
        true
    }

    /// Pump callback: the stream died; close it and every subscription. A dead
    /// echo-cancelling stream is replaced by the plain one instead (subscribers keep going).
    fn fail_run(self: &Arc<Self>, run_id: u64, err: &AudioError) {
        let mut lc = lock(&self.lifecycle);
        if lc.as_ref().is_none_or(|r| r.id != run_id) {
            return;
        }
        let was_duplex = lc.as_ref().is_some_and(|r| r.duplex);
        if let Some(run) = lc.take() {
            run.shutdown();
        }
        if was_duplex {
            self.link.set_disabled(true);
            tracing::warn!(
                error = %err,
                "the echo-cancelling microphone failed; continuing on the plain one without \
                 talking over Emily"
            );
            self.core.end_run_keep_ring();
            match self.start_run(true) {
                Ok(run) => *lc = Some(run),
                Err(e) => {
                    tracing::warn!(error = %e, "microphone stream failed; closing it");
                    self.core.fail_all(&e);
                }
            }
            return;
        }
        tracing::warn!(error = %err, "microphone stream failed; closing it");
        self.core.fail_all(err);
    }
}

/// A process-wide shared microphone. Cheap to clone (`Arc` inside); `Send + Sync`.
#[derive(Clone)]
pub struct MicHub {
    inner: Arc<Inner>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_send<T: Send>() {}
    assert_send_sync::<MicHub>();
    assert_send_sync::<MicFeeder>();
    assert_send::<MicSubscription>();
};

impl MicHub {
    /// A hub on the real microphone. `device` is an input device name (`None`, or a name that
    /// is not found, means the default input). Touches no hardware until the first
    /// [`subscribe`](Self::subscribe).
    pub fn new(device: Option<String>) -> MicHub {
        let link = EchoLink::new();
        #[cfg(target_os = "macos")]
        let duplex: Option<Arc<dyn InputSource>> =
            Some(Arc::new(crate::vpio::VpioSource::new(link.clone())));
        #[cfg(windows)]
        let duplex: Option<Arc<dyn InputSource>> =
            Some(Arc::new(crate::wasapi_aec::WasapiSource::new(link.clone())));
        #[cfg(not(any(target_os = "macos", windows)))]
        let duplex: Option<Arc<dyn InputSource>> = None;
        Self::with_sources(
            Arc::new(CpalSource),
            duplex,
            link,
            device,
            HubTimings::default(),
        )
    }

    pub(crate) fn with_source(
        source: Arc<dyn InputSource>,
        device: Option<String>,
        timings: HubTimings,
    ) -> MicHub {
        Self::with_sources(source, None, EchoLink::new(), device, timings)
    }

    pub(crate) fn with_sources(
        source: Arc<dyn InputSource>,
        duplex: Option<Arc<dyn InputSource>>,
        link: EchoLink,
        device: Option<String>,
        timings: HubTimings,
    ) -> MicHub {
        MicHub {
            inner: Arc::new(Inner {
                source,
                duplex,
                link,
                want_duplex: AtomicBool::new(false),
                timings,
                cfg: Mutex::new(DeviceSelection {
                    device,
                    avoid_bluetooth: false,
                }),
                lifecycle: Mutex::new(None),
                core: Arc::new(Core::default()),
                next_run: AtomicU64::new(1),
                bluetooth_logged: AtomicBool::new(false),
            }),
        }
    }

    /// The link a [`crate::Player`] uses to play through the echo-cancelling stream while it
    /// runs (see [`Player::set_echo`](crate::Player::set_echo)).
    pub fn echo_link(&self) -> EchoLink {
        self.inner.link.clone()
    }

    /// Use the echo-cancelling microphone (the macOS voice-processing unit, or Windows
    /// communications-mode streams; either also plays Emily's voice) instead of the plain one, or go back. Meant for the duration of a
    /// conversation: while it is on, other apps' audio is ducked slightly.
    ///
    /// If the stream is open it is swapped right away (this blocks while the new one opens);
    /// subscribers and the ring buffer stay, with a short gap in the audio. If it is closed the
    /// next [`subscribe`](Self::subscribe) opens the right kind. Any failure falls back to the
    /// plain microphone with a warning and leaves the unit off until this is called with `false`
    /// (which ends that conversation's failure).
    ///
    /// Has no effect on platforms without the unit, or when an input device is selected by name
    /// (the unit binds to the default devices).
    pub fn set_echo_cancel(&self, on: bool) {
        self.inner.want_duplex.store(on, Ordering::Release);
        if !on {
            self.inner.link.set_disabled(false);
        }
        self.inner.reopen_if_stale();
    }

    /// Is echo cancellation what the hub was asked for and able to do (the stream may still be
    /// closed)? `false` after a failure.
    pub fn echo_cancel_possible(&self) -> bool {
        let cfg = lock(&self.inner.cfg).clone();
        self.inner.effective_duplex(&cfg)
    }

    /// Subscribe to the live audio, opening the stream if this is the first subscriber.
    ///
    /// Fails with [`AudioError::PermissionDenied`], [`AudioError::NoInputDevice`] or
    /// [`AudioError::Device`] when the microphone cannot be opened (waiting at most 3 s for
    /// CoreAudio). Note that on macOS a denied microphone can also appear as an all-zero stream
    /// rather than an error; see [`silent_input`](Self::silent_input).
    pub fn subscribe(&self) -> Result<MicSubscription, AudioError> {
        self.subscribe_inner(None).map(|(sub, _)| sub)
    }

    /// Like [`subscribe`](Self::subscribe), but also returns the audio captured since `since`
    /// (from the ring buffer, at most ~2 s back). The returned samples and the subscription
    /// join seamlessly: no sample is missing or repeated between them.
    pub fn subscribe_with_preroll(
        &self,
        since: Instant,
    ) -> Result<(MicSubscription, Vec<f32>), AudioError> {
        self.subscribe_inner(Some(since))
    }

    fn subscribe_inner(
        &self,
        since: Option<Instant>,
    ) -> Result<(MicSubscription, Vec<f32>), AudioError> {
        let mut lc = lock(&self.inner.lifecycle);
        if lc.is_none() {
            *lc = Some(self.inner.start_run(false)?);
        }
        let (id, rx, shared, preroll) = self.inner.core.add_subscriber(since);
        drop(lc);
        Ok((
            MicSubscription {
                rx,
                id,
                shared,
                hub: self.clone(),
            },
            preroll,
        ))
    }

    /// The audio captured at or after `since`, from the ring buffer (about the last 2 s). Empty
    /// when the stream is closed or `since` is in the future.
    pub fn preroll_since(&self, since: Instant) -> Vec<f32> {
        self.inner.core.preroll(since)
    }

    /// Select the input device (`None` is the default input). If the stream is open on another
    /// device it is reopened right away (subscribers keep their subscriptions and see a short
    /// gap; the ring buffer restarts).
    pub fn set_device(&self, device: Option<String>) {
        {
            let mut cfg = lock(&self.inner.cfg);
            if cfg.device == device {
                return;
            }
            cfg.device = device;
        }
        self.inner.reopen_if_stale();
    }

    /// With `avoid` set and the selected (or default) input being Bluetooth, use the built-in
    /// microphone instead (or the first non-Bluetooth input), so listening for the wake word
    /// does not drop the headphones to the low-quality hands-free profile. Logged once.
    ///
    /// If the stream is open and the change matters (it is on a Bluetooth microphone and `avoid`
    /// is now set, or it is on the substitute and `avoid` is now cleared) it is reopened right
    /// away, which restarts the ring buffer: switch this while only the wake listener is
    /// subscribed, not in the middle of a capture.
    pub fn set_avoid_bluetooth(&self, avoid: bool) {
        {
            let mut cfg = lock(&self.inner.cfg);
            if cfg.avoid_bluetooth == avoid {
                return;
            }
            cfg.avoid_bluetooth = avoid;
        }
        self.inner.reopen_if_stale();
    }

    /// Is the input stream open right now?
    pub fn is_open(&self) -> bool {
        self.inner.core.open.load(Ordering::Acquire)
    }

    /// `true` when the stream's first ~500 ms were digital silence (exact zeros), which is how
    /// macOS delivers audio when microphone permission is denied. Cleared as soon as a non-zero
    /// sample arrives or the stream is reopened.
    pub fn silent_input(&self) -> bool {
        self.inner.core.silent.load(Ordering::Acquire)
    }

    /// How many times the stream has been opened (so a consumer can tell "again" from "still
    /// the same open", e.g. to report a permission problem once per open).
    pub fn open_count(&self) -> u64 {
        self.inner.core.generation.load(Ordering::Acquire)
    }

    /// Number of live subscriptions.
    pub fn subscriber_count(&self) -> usize {
        self.inner.core.subscribers()
    }

    /// A hub fed by a [`MicFeeder`] instead of hardware: for tests and for driving the audio
    /// pipeline from files. `rate` is the sample rate of the audio pushed into the feeder.
    pub fn with_feeder(rate: u32) -> (MicHub, MicFeeder) {
        Self::with_feeder_timings(rate, HubTimings::default())
    }

    pub(crate) fn with_feeder_timings(rate: u32, timings: HubTimings) -> (MicHub, MicFeeder) {
        let shared = Arc::new(FeederShared::new(rate));
        let hub = Self::with_source(
            Arc::new(FeederSource {
                shared: Arc::clone(&shared),
            }),
            None,
            timings,
        );
        (hub, MicFeeder { shared })
    }

    #[cfg(test)]
    fn published(&self) -> u64 {
        self.inner.core.published.load(Ordering::Acquire)
    }
}

impl std::fmt::Debug for MicHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicHub")
            .field("open", &self.is_open())
            .field("subscribers", &self.subscriber_count())
            .finish()
    }
}

/// A live view of the microphone. Dropping it unsubscribes; the stream closes about a second
/// after the last subscription is dropped.
pub struct MicSubscription {
    rx: Receiver<MicChunk>,
    id: u64,
    shared: Arc<SubShared>,
    hub: MicHub,
}

impl MicSubscription {
    /// The next chunk, or `None` after `timeout` without one, or when the hub's stream failed
    /// and the queue is drained (see [`is_closed`](Self::is_closed)).
    pub fn recv_timeout(&self, timeout: Duration) -> Option<MicChunk> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// Everything already queued, without waiting.
    pub fn try_iter(&self) -> impl Iterator<Item = MicChunk> + '_ {
        self.rx.try_iter()
    }

    /// `true` once the hub's stream failed (device unplugged, permission revoked, ...). The
    /// queue can still hold chunks captured before the failure. Subscribe again to reopen.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Why the stream closed, once [`is_closed`](Self::is_closed).
    pub fn close_error(&self) -> Option<AudioError> {
        lock(&self.shared.error).as_ref().map(clone_error)
    }

    /// The hub this subscription belongs to.
    pub fn hub(&self) -> &MicHub {
        &self.hub
    }
}

impl Drop for MicSubscription {
    fn drop(&mut self) {
        self.hub.inner.core.remove_subscriber(self.id);
    }
}

impl std::fmt::Debug for MicSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicSubscription")
            .field("id", &self.id)
            .field("closed", &self.is_closed())
            .finish()
    }
}

// ---------------------------------------------------------------------------------------
// Pump thread
// ---------------------------------------------------------------------------------------

struct Pump {
    core: Arc<Core>,
    hub: Weak<Inner>,
    run_id: u64,
    stop: Arc<AtomicBool>,
    timings: HubTimings,
    rx: Receiver<RawChunk>,
    free_tx: SyncSender<Vec<f32>>,
    overruns: Arc<AtomicU64>,
    failure: Arc<Failure>,
    resampler: StreamResampler,
    /// Output samples per input sample.
    ratio: f64,
    rate: u32,
    /// `None` for the echo-cancelling stream (see `start_run`).
    probe: Option<ZeroProbe>,
    /// Input frames received so far, and when the latest of them was captured.
    in_frames: u64,
    last_in_end: Instant,
    /// Output samples emitted as chunks so far.
    out_total: u64,
    /// Resampled audio not yet forming a whole chunk.
    acc: Vec<f32>,
    last_end: Option<Instant>,
    idle_since: Option<Instant>,
    last_data: Instant,
    logged_overruns: u64,
    last_overrun_check: Instant,
}

impl Pump {
    fn run(mut self) {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            match self.rx.recv_timeout(POLL) {
                Ok(raw) => {
                    self.last_data = Instant::now();
                    self.handle(raw);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    // Stopping the stream drops its callbacks, which ends this channel: that
                    // is the stop we were asked for, not a failure. (Reporting it would wait
                    // for the lifecycle lock that the stopper holds while it joins this
                    // thread, and the join would time out.)
                    if !self.stop.load(Ordering::Acquire) {
                        self.fail(&AudioError::Device("the input stream ended".into()));
                    }
                    return;
                }
            }
            if let Some(e) = self.failure.take() {
                if !self.stop.load(Ordering::Acquire) {
                    self.fail(&e);
                }
                return;
            }
            self.log_overruns();
            if self.core.subscribers() == 0 {
                let since = *self.idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= self.timings.close_grace {
                    match self.hub.upgrade() {
                        None => return,
                        Some(hub) if hub.close_if_idle(self.run_id) => return,
                        Some(_) => self.idle_since = None,
                    }
                }
            } else {
                self.idle_since = None;
                if self.last_data.elapsed() >= self.timings.stall_timeout {
                    self.fail(&AudioError::Device(
                        "the microphone stopped delivering audio".into(),
                    ));
                    return;
                }
            }
        }
    }

    fn fail(&self, err: &AudioError) {
        match self.hub.upgrade() {
            Some(hub) => hub.fail_run(self.run_id, err),
            None => self.core.fail_all(err),
        }
    }

    fn log_overruns(&mut self) {
        if self.last_overrun_check.elapsed() < DROP_LOG_EVERY {
            return;
        }
        self.last_overrun_check = Instant::now();
        let total = self.overruns.load(Ordering::Relaxed);
        if total > self.logged_overruns {
            tracing::warn!(
                dropped_chunks = total - self.logged_overruns,
                "microphone hub fell behind; dropped audio from the device"
            );
            self.logged_overruns = total;
        }
    }

    fn handle(&mut self, raw: RawChunk) {
        if self.probe.as_mut().is_some_and(|p| p.feed(&raw.samples)) {
            self.core.silent.store(true, Ordering::Release);
            tracing::warn!(
                "microphone is delivering only silence (exact zeros); macOS may be denying access — \
                 check System Settings → Privacy & Security → Microphone"
            );
        } else if self.core.silent.load(Ordering::Acquire) && raw.samples.iter().any(|&s| s != 0.0)
        {
            self.core.silent.store(false, Ordering::Release);
            tracing::info!("microphone is delivering audio now");
        }

        self.in_frames += raw.samples.len() as u64;
        self.last_in_end = raw.end;
        match self.resampler.push(&raw.samples) {
            Ok(out) => self.acc.extend(out),
            Err(e) => tracing::error!(error = %e, "microphone resampling failed"),
        }
        let mut buf = raw.samples;
        buf.clear();
        let _ = self.free_tx.try_send(buf);

        while self.acc.len() >= CHUNK_SAMPLES {
            if self.stop.load(Ordering::Acquire) {
                // Replaced or closed: never publish into a newer run's timeline.
                return;
            }
            let samples: Arc<[f32]> = Arc::from(&self.acc[..CHUNK_SAMPLES]);
            self.acc.drain(..CHUNK_SAMPLES);
            self.out_total += CHUNK_SAMPLES as u64;
            let end = self.time_of_output_sample(self.out_total);
            self.last_end = Some(end);
            self.core.publish(&MicChunk { samples, end });
        }
    }

    /// The capture time of the output sample just before index `n`, derived from the newest
    /// device timestamp: output sample `n` corresponds to input frame `n / ratio` (the
    /// resampler's own delay is already removed), and input frames are `1 / rate` s apart.
    fn time_of_output_sample(&self, n: u64) -> Instant {
        let behind_frames = (self.in_frames as f64 - n as f64 / self.ratio).max(0.0);
        let behind = Duration::from_secs_f64(behind_frames / f64::from(self.rate));
        let end = self
            .last_in_end
            .checked_sub(behind)
            .unwrap_or(self.last_in_end);
        // Callback jitter must never make time run backwards.
        self.last_end.map_or(end, |prev| prev.max(end))
    }
}

// ---------------------------------------------------------------------------------------
// Feeder: a hardware-free source
// ---------------------------------------------------------------------------------------

struct FeederLink {
    tx: SyncSender<RawChunk>,
    failure: Arc<Failure>,
}

struct FeederShared {
    rate: u32,
    link: Mutex<Option<FeederLink>>,
    opens: AtomicUsize,
    closes: AtomicUsize,
    fail_next_open: Mutex<Option<AudioError>>,
    last_selection: Mutex<Option<DeviceSelection>>,
    /// Pretend the "default device" is Bluetooth (so `avoid_bluetooth` swaps it).
    bluetooth: AtomicBool,
}

impl FeederShared {
    fn new(rate: u32) -> Self {
        Self {
            rate,
            link: Mutex::new(None),
            opens: AtomicUsize::new(0),
            closes: AtomicUsize::new(0),
            fail_next_open: Mutex::new(None),
            last_selection: Mutex::new(None),
            bluetooth: AtomicBool::new(false),
        }
    }
}

struct FeederSource {
    shared: Arc<FeederShared>,
}

struct FeederGuard(Arc<FeederShared>);

impl Drop for FeederGuard {
    fn drop(&mut self) {
        *lock(&self.0.link) = None;
        self.0.closes.fetch_add(1, Ordering::AcqRel);
    }
}

impl InputSource for FeederSource {
    fn open(&self, selection: &DeviceSelection) -> Result<InputStream, AudioError> {
        let sh = &self.shared;
        if let Some(e) = lock(&sh.fail_next_open).take() {
            return Err(e);
        }
        let (tx, rx) = mpsc::sync_channel::<RawChunk>(POOL);
        // Nobody recycles buffers here: the pump's `try_send` just fails and the buffer drops.
        let (free_tx, _free_rx) = mpsc::sync_channel::<Vec<f32>>(1);
        let failure = Arc::new(Failure::default());
        *lock(&sh.link) = Some(FeederLink {
            tx,
            failure: Arc::clone(&failure),
        });
        *lock(&sh.last_selection) = Some(selection.clone());
        sh.opens.fetch_add(1, Ordering::AcqRel);
        let bt = sh.bluetooth.load(Ordering::Acquire);
        Ok(InputStream {
            rate: sh.rate,
            device: selection.device.clone().unwrap_or_else(|| "feeder".into()),
            bluetooth: bt && !selection.avoid_bluetooth,
            avoided_bluetooth: bt && selection.avoid_bluetooth,
            rx,
            free_tx,
            overruns: Arc::new(AtomicU64::new(0)),
            failure,
            guard: Box::new(FeederGuard(Arc::clone(sh))),
        })
    }
}

/// Pushes audio into a hub created by [`MicHub::with_feeder`], standing in for the microphone.
#[derive(Clone)]
pub struct MicFeeder {
    shared: Arc<FeederShared>,
}

impl MicFeeder {
    /// Deliver `samples` (at the feeder's rate) as if they had just been captured. Returns
    /// `false` when the hub's stream is not open (the audio is discarded).
    pub fn push(&self, samples: &[f32]) -> bool {
        self.push_at(samples, Instant::now())
    }

    /// Like [`push`](Self::push) with an explicit capture time for the last sample.
    pub fn push_at(&self, samples: &[f32], end: Instant) -> bool {
        let tx = lock(&self.shared.link).as_ref().map(|l| l.tx.clone());
        tx.is_some_and(|tx| {
            tx.send(RawChunk {
                samples: samples.to_vec(),
                end,
            })
            .is_ok()
        })
    }

    /// Is the hub's stream open?
    pub fn is_open(&self) -> bool {
        lock(&self.shared.link).is_some()
    }

    /// How many times the hub opened the stream.
    pub fn opens(&self) -> usize {
        self.shared.opens.load(Ordering::Acquire)
    }

    /// How many times the hub closed the stream.
    pub fn closes(&self) -> usize {
        self.shared.closes.load(Ordering::Acquire)
    }

    /// Make the next open fail with `err`.
    pub fn fail_next_open(&self, err: AudioError) {
        *lock(&self.shared.fail_next_open) = Some(err);
    }

    /// Simulate a device error on the open stream.
    pub fn fail_stream(&self, err: AudioError) {
        if let Some(link) = lock(&self.shared.link).as_ref() {
            link.failure.set(err);
        }
    }

    /// Pretend the default input is a Bluetooth device.
    pub fn set_bluetooth(&self, bluetooth: bool) {
        self.shared.bluetooth.store(bluetooth, Ordering::Release);
    }

    /// The device selection of the most recent open.
    pub fn last_device(&self) -> Option<String> {
        lock(&self.shared.last_selection)
            .as_ref()
            .and_then(|s| s.device.clone())
    }

    /// Did the most recent open ask to avoid Bluetooth?
    pub fn last_avoided_bluetooth(&self) -> bool {
        lock(&self.shared.last_selection)
            .as_ref()
            .is_some_and(|s| s.avoid_bluetooth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick() -> HubTimings {
        HubTimings {
            close_grace: Duration::from_millis(250),
            stall_timeout: Duration::from_secs(5),
        }
    }

    fn hub() -> (MicHub, MicFeeder) {
        MicHub::with_feeder_timings(16_000, quick())
    }

    #[test]
    fn stopping_the_stream_does_not_wait_for_the_pump_to_time_out() {
        // Stopping a stream drops its callbacks, which disconnects the pump's channel while
        // the stopper holds the lifecycle lock and waits for the pump: the pump must just
        // leave at once, not wait for the lock until the join times out and it is detached.
        let (hub, feeder) = hub();
        let _sub = hub.subscribe().unwrap();
        assert!(feeder.is_open());
        let started = Instant::now();
        hub.set_device(Some("another microphone".into()));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "took {:?}",
            started.elapsed()
        );
    }

    /// Samples whose value encodes their index, so any slice can be located exactly.
    fn ramp(from: usize, n: usize) -> Vec<f32> {
        (from..from + n).map(|i| i as f32 * 1e-5).collect()
    }

    fn index_of(v: f32) -> usize {
        (v / 1e-5).round() as usize
    }

    fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Push `chunks` x 320 ramp samples and wait until the hub published them all.
    fn feed_chunks(
        hub: &MicHub,
        feeder: &MicFeeder,
        start_chunk: usize,
        chunks: usize,
        t0: Instant,
    ) {
        let before = hub.published();
        for k in start_chunk..start_chunk + chunks {
            let end = t0 + samples_to_duration((k + 1) * CHUNK_SAMPLES);
            assert!(feeder.push_at(&ramp(k * CHUNK_SAMPLES, CHUNK_SAMPLES), end));
        }
        wait_for("chunks to be published", || {
            hub.published() >= before + chunks as u64
        });
    }

    #[test]
    fn construction_touches_no_hardware() {
        let (hub, feeder) = hub();
        assert!(!hub.is_open());
        assert_eq!(feeder.opens(), 0);
        assert_eq!(hub.open_count(), 0);
    }

    #[test]
    fn fan_out_delivers_every_chunk_to_every_subscriber() {
        let (hub, feeder) = hub();
        let a = hub.subscribe().unwrap();
        let b = hub.subscribe().unwrap();
        assert_eq!(feeder.opens(), 1, "one stream serves both subscribers");
        assert_eq!(hub.subscriber_count(), 2);
        let t0 = Instant::now();
        feed_chunks(&hub, &feeder, 0, 10, t0);
        let got_a: Vec<MicChunk> = a.try_iter().collect();
        let got_b: Vec<MicChunk> = b.try_iter().collect();
        assert_eq!(got_a.len(), 10);
        assert_eq!(got_b.len(), 10);
        let flat: Vec<f32> = got_a
            .iter()
            .flat_map(|c| c.samples.iter().copied())
            .collect();
        assert_eq!(flat, ramp(0, 10 * CHUNK_SAMPLES));
        for (x, y) in got_a.iter().zip(&got_b) {
            assert!(
                Arc::ptr_eq(&x.samples, &y.samples),
                "chunks are shared, not copied"
            );
            assert_eq!(x.samples.len(), CHUNK_SAMPLES);
        }
    }

    #[test]
    fn arbitrary_push_sizes_are_rechunked_to_fixed_chunks() {
        let (hub, feeder) = hub();
        let sub = hub.subscribe().unwrap();
        let t0 = Instant::now();
        // 7 pushes of 100 samples: 700 samples = 2 whole chunks + 60 left over.
        for k in 0..7 {
            let end = t0 + samples_to_duration((k + 1) * 100);
            assert!(feeder.push_at(&ramp(k * 100, 100), end));
        }
        wait_for("two chunks", || hub.published() >= 2);
        thread::sleep(Duration::from_millis(50));
        let got: Vec<MicChunk> = sub.try_iter().collect();
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|c| c.samples.len() == CHUNK_SAMPLES));
    }

    #[test]
    fn slow_subscriber_loses_chunks_but_never_blocks_the_others() {
        let (hub, feeder) = hub();
        let slow = hub.subscribe().unwrap();
        let fast = hub.subscribe().unwrap();
        let reader = thread::spawn(move || {
            let mut n = 0usize;
            while n < SUBSCRIBER_QUEUE + 100 {
                if fast.recv_timeout(Duration::from_secs(3)).is_none() {
                    break;
                }
                n += 1;
            }
            n
        });
        let t0 = Instant::now();
        let total = SUBSCRIBER_QUEUE + 100;
        let started = Instant::now();
        for k in 0..total {
            let end = t0 + samples_to_duration((k + 1) * CHUNK_SAMPLES);
            assert!(feeder.push_at(&ramp(0, CHUNK_SAMPLES), end));
        }
        assert_eq!(
            reader.join().unwrap(),
            total,
            "the fast subscriber saw everything"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        // The slow one kept its queue's worth and lost the rest.
        assert_eq!(slow.try_iter().count(), SUBSCRIBER_QUEUE);
    }

    #[test]
    fn preroll_returns_exactly_the_samples_since_the_instant() {
        let (hub, feeder) = hub();
        let _sub = hub.subscribe().unwrap();
        let t0 = Instant::now();
        // 1 s of audio: 50 chunks, sample i captured at t0 + i/16000.
        feed_chunks(&hub, &feeder, 0, 50, t0);

        // On a chunk boundary.
        let p = hub.preroll_since(t0 + Duration::from_millis(500));
        assert_eq!(p.len(), 8_000);
        assert_eq!(index_of(p[0]), 8_000);
        assert_eq!(index_of(p[p.len() - 1]), 15_999);

        // Mid-chunk: trimmed to the sample (start of sample 4_800 + 100 = 4_900).
        let p = hub.preroll_since(t0 + samples_to_duration(4_900));
        assert!(p.len().abs_diff(16_000 - 4_900) <= 1, "{}", p.len());
        assert!(index_of(p[0]).abs_diff(4_900) <= 1, "{}", index_of(p[0]));
        // Consecutive: nothing repeated or skipped.
        assert!(p.windows(2).all(|w| index_of(w[1]) == index_of(w[0]) + 1));

        // Before the first sample: everything we have.
        assert_eq!(
            hub.preroll_since(t0 - Duration::from_secs(10)).len(),
            16_000
        );
        // In the future: nothing.
        assert!(hub.preroll_since(t0 + Duration::from_secs(10)).is_empty());
    }

    #[test]
    fn ring_buffer_keeps_about_two_seconds() {
        let (hub, feeder) = hub();
        let _sub = hub.subscribe().unwrap();
        let t0 = Instant::now();
        // 5 s of audio.
        feed_chunks(&hub, &feeder, 0, 250, t0);
        let all = hub.preroll_since(t0 - Duration::from_secs(1));
        assert_eq!(all.len(), RING_SAMPLES);
        assert_eq!(index_of(all[0]), 5 * 16_000 - RING_SAMPLES);
        assert_eq!(index_of(all[all.len() - 1]), 5 * 16_000 - 1);
    }

    #[test]
    fn subscribe_with_preroll_joins_history_and_live_without_overlap_or_gap() {
        let (hub, feeder) = hub();
        let _first = hub.subscribe().unwrap();
        let t0 = Instant::now();
        feed_chunks(&hub, &feeder, 0, 25, t0); // 0.5 s of history
        let since = t0 + Duration::from_millis(200);
        let (sub, preroll) = hub.subscribe_with_preroll(since).unwrap();
        feed_chunks(&hub, &feeder, 25, 25, t0); // 0.5 s live
        let mut all = preroll;
        all.extend(sub.try_iter().flat_map(|c| c.samples.to_vec()));
        assert_eq!(index_of(all[0]), 3_200);
        assert_eq!(all.len(), 16_000 - 3_200);
        assert!(all.windows(2).all(|w| index_of(w[1]) == index_of(w[0]) + 1));
    }

    #[test]
    fn resamples_device_audio_to_16k_and_keeps_timestamps_honest() {
        let (hub, feeder) = MicHub::with_feeder_timings(48_000, quick());
        let sub = hub.subscribe().unwrap();
        let t0 = Instant::now();
        // 1 s of 48 kHz audio in 20 ms device chunks.
        for k in 0..50u32 {
            let end = t0 + Duration::from_millis(20 * u64::from(k + 1));
            let tone: Vec<f32> = (0..960)
                .map(|i| ((k as usize * 960 + i) as f32 * 0.05).sin() * 0.5)
                .collect();
            assert!(feeder.push_at(&tone, end));
        }
        // Wait for the chunks up to 900 ms (checked below): 45 of the 50, the rest may still
        // be inside the resampler. Waiting for fewer made this test race the feeder thread.
        wait_for("resampled chunks", || hub.published() >= 45);
        let chunks: Vec<MicChunk> = sub.try_iter().collect();
        let total: usize = chunks.iter().map(|c| c.samples.len()).sum();
        // 1 s at 16 kHz, minus what the resampler still holds back.
        assert!((13_000..=16_000).contains(&total), "{total}");
        for c in &chunks {
            assert_eq!(c.samples.len(), CHUNK_SAMPLES);
        }
        // Timestamps advance by one chunk (20 ms) each, within a rounding error, and the
        // newest chunk ends no later than the newest device timestamp.
        for w in chunks.windows(2) {
            let step = w[1].end - w[0].end;
            assert!(
                step.abs_diff(Duration::from_millis(20)) < Duration::from_millis(1),
                "{step:?}"
            );
        }
        let last = chunks.last().unwrap();
        assert!(last.end <= t0 + Duration::from_millis(1000));
        assert!(last.end >= t0 + Duration::from_millis(900));
    }

    #[test]
    fn closes_about_a_grace_period_after_the_last_unsubscribe() {
        let (hub, feeder) = hub();
        let a = hub.subscribe().unwrap();
        let b = hub.subscribe().unwrap();
        assert!(hub.is_open() && feeder.is_open());
        drop(a);
        thread::sleep(Duration::from_millis(400));
        assert!(feeder.is_open(), "still one subscriber");
        let left = Instant::now();
        drop(b);
        thread::sleep(Duration::from_millis(50));
        assert!(feeder.is_open(), "within the grace period");
        wait_for("close", || !feeder.is_open());
        assert!(
            left.elapsed() >= Duration::from_millis(240),
            "{:?}",
            left.elapsed()
        );
        // The stream is shut down first, then the hub marks itself closed.
        wait_for("hub closed", || !hub.is_open());
        assert_eq!((feeder.opens(), feeder.closes()), (1, 1));
        assert!(hub.preroll_since(left - Duration::from_secs(5)).is_empty());
    }

    #[test]
    fn resubscribing_within_the_grace_period_keeps_the_stream() {
        let (hub, feeder) = hub();
        drop(hub.subscribe().unwrap());
        thread::sleep(Duration::from_millis(60));
        let _again = hub.subscribe().unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(feeder.is_open());
        assert_eq!((feeder.opens(), feeder.closes()), (1, 0));
        assert_eq!(hub.open_count(), 1);
    }

    #[test]
    fn subscribing_after_the_close_reopens() {
        let (hub, feeder) = hub();
        drop(hub.subscribe().unwrap());
        wait_for("close", || !feeder.is_open());
        let sub = hub.subscribe().unwrap();
        assert_eq!(feeder.opens(), 2);
        assert_eq!(hub.open_count(), 2);
        assert!(feeder.push(&ramp(0, CHUNK_SAMPLES)));
        assert!(sub.recv_timeout(Duration::from_secs(2)).is_some());
    }

    #[test]
    fn open_failure_is_reported_and_retried_on_the_next_subscribe() {
        let (hub, feeder) = hub();
        feeder.fail_next_open(AudioError::PermissionDenied);
        assert!(matches!(hub.subscribe(), Err(AudioError::PermissionDenied)));
        assert!(!hub.is_open());
        assert_eq!(hub.subscriber_count(), 0);
        let _ok = hub.subscribe().unwrap();
        assert!(hub.is_open());
    }

    #[test]
    fn a_device_error_closes_the_stream_and_the_next_subscribe_reopens_it() {
        let (hub, feeder) = hub();
        let sub = hub.subscribe().unwrap();
        feeder.fail_stream(AudioError::Device("unplugged".into()));
        wait_for("subscription to close", || sub.is_closed());
        assert!(matches!(sub.close_error(), Some(AudioError::Device(m)) if m == "unplugged"));
        assert!(sub.recv_timeout(Duration::from_millis(10)).is_none());
        wait_for("stream to close", || !feeder.is_open());
        assert!(!hub.is_open());
        let again = hub.subscribe().unwrap();
        assert_eq!(feeder.opens(), 2);
        assert!(!again.is_closed());
    }

    #[test]
    fn a_stalled_stream_is_closed() {
        let (hub, feeder) = MicHub::with_feeder_timings(
            16_000,
            HubTimings {
                close_grace: Duration::from_secs(5),
                stall_timeout: Duration::from_millis(200),
            },
        );
        let sub = hub.subscribe().unwrap();
        assert!(feeder.push(&ramp(0, CHUNK_SAMPLES)));
        wait_for("stall detection", || sub.is_closed());
        assert!(!hub.is_open());
    }

    #[test]
    fn silent_input_flag_follows_the_stream() {
        let (hub, feeder) = hub();
        let _sub = hub.subscribe().unwrap();
        assert!(!hub.silent_input());
        // 400 ms of zeros: not yet conclusive.
        assert!(feeder.push(&vec![0.0; 6_400]));
        wait_for("zeros", || hub.published() >= 20);
        assert!(!hub.silent_input());
        // 600 ms in total: the probe window (500 ms) was all zeros.
        assert!(feeder.push(&vec![0.0; 3_200]));
        wait_for("flag", || hub.silent_input());
        // Live audio arrives later (permission granted): the flag clears.
        assert!(feeder.push(&ramp(1, CHUNK_SAMPLES)));
        wait_for("flag cleared", || !hub.silent_input());
    }

    #[test]
    fn a_live_microphone_never_raises_the_silent_flag() {
        let (hub, feeder) = hub();
        let _sub = hub.subscribe().unwrap();
        assert!(feeder.push(&ramp(1, 16_000)));
        wait_for("audio", || hub.published() >= 50);
        assert!(!hub.silent_input());
    }

    #[test]
    fn set_device_reopens_an_open_stream_and_keeps_subscribers() {
        let (hub, feeder) = hub();
        let sub = hub.subscribe().unwrap();
        hub.set_device(Some("USB Mic".into()));
        assert_eq!((feeder.opens(), feeder.closes()), (2, 1));
        assert_eq!(feeder.last_device().as_deref(), Some("USB Mic"));
        assert!(feeder.push(&ramp(0, CHUNK_SAMPLES)));
        assert!(
            sub.recv_timeout(Duration::from_secs(2)).is_some(),
            "same subscription"
        );
        // Same device again: nothing to do.
        hub.set_device(Some("USB Mic".into()));
        assert_eq!(feeder.opens(), 2);
    }

    #[test]
    fn set_device_on_a_closed_hub_just_remembers_it() {
        let (hub, feeder) = hub();
        hub.set_device(Some("USB Mic".into()));
        assert_eq!(feeder.opens(), 0);
        let _sub = hub.subscribe().unwrap();
        assert_eq!(feeder.last_device().as_deref(), Some("USB Mic"));
    }

    #[test]
    fn avoid_bluetooth_switches_a_bluetooth_stream_and_back() {
        let (hub, feeder) = hub();
        feeder.set_bluetooth(true);
        let _sub = hub.subscribe().unwrap();
        assert!(!feeder.last_avoided_bluetooth());

        hub.set_avoid_bluetooth(true);
        assert_eq!(feeder.opens(), 2, "reopened on the substitute microphone");
        assert!(feeder.last_avoided_bluetooth());
        hub.set_avoid_bluetooth(true);
        assert_eq!(feeder.opens(), 2, "no-op when unchanged");

        hub.set_avoid_bluetooth(false);
        assert_eq!(feeder.opens(), 3, "back to the Bluetooth microphone");
        assert!(!feeder.last_avoided_bluetooth());
    }

    #[test]
    fn avoid_bluetooth_does_not_reopen_a_stream_that_is_not_bluetooth() {
        let (hub, feeder) = hub();
        let _sub = hub.subscribe().unwrap();
        hub.set_avoid_bluetooth(true);
        hub.set_avoid_bluetooth(false);
        assert_eq!(feeder.opens(), 1);
    }

    #[test]
    fn dropping_every_handle_closes_the_stream() {
        let (hub, feeder) = hub();
        let sub = hub.subscribe().unwrap();
        drop(hub);
        assert!(feeder.is_open(), "the subscription keeps the hub alive");
        drop(sub);
        wait_for("close", || !feeder.is_open());
    }

    /// A hub with a plain feeder and a separate "echo-cancelling" feeder.
    fn echo_hub() -> (MicHub, MicFeeder, MicFeeder) {
        let plain = Arc::new(FeederShared::new(16_000));
        let duplex = Arc::new(FeederShared::new(16_000));
        let hub = MicHub::with_sources(
            Arc::new(FeederSource {
                shared: Arc::clone(&plain),
            }),
            Some(Arc::new(FeederSource {
                shared: Arc::clone(&duplex),
            })),
            EchoLink::new(),
            None,
            quick(),
        );
        (
            hub,
            MicFeeder { shared: plain },
            MicFeeder { shared: duplex },
        )
    }

    #[test]
    fn echo_switch_keeps_subscribers_and_the_ring_buffer() {
        let (hub, plain, duplex) = echo_hub();
        let link = hub.echo_link();
        let sub = hub.subscribe().unwrap();
        let t0 = Instant::now();
        feed_chunks(&hub, &plain, 0, 5, t0);
        assert!(!link.is_active());

        hub.set_echo_cancel(true);
        assert!(link.is_active());
        assert!(!plain.is_open() && duplex.is_open());
        assert_eq!((plain.opens(), plain.closes(), duplex.opens()), (1, 1, 1));
        assert_eq!(
            hub.preroll_since(t0).len(),
            5 * CHUNK_SAMPLES,
            "history survives the switch"
        );
        assert_eq!(hub.subscriber_count(), 1);

        feed_chunks(&hub, &duplex, 5, 2, t0);
        assert_eq!(hub.preroll_since(t0).len(), 7 * CHUNK_SAMPLES);
        // The same subscription sees the old stream's chunks and then the new one's.
        let got: Vec<MicChunk> = sub.try_iter().collect();
        assert_eq!(got.len(), 7);
        assert_eq!(index_of(got[6].samples[0]), 6 * CHUNK_SAMPLES);

        hub.set_echo_cancel(false);
        assert!(!link.is_active());
        assert!(plain.is_open() && !duplex.is_open());
        assert_eq!(plain.opens(), 2);
        // Asking for the same thing again does nothing.
        hub.set_echo_cancel(false);
        assert_eq!(plain.opens(), 2);
    }

    #[test]
    fn echo_on_a_closed_hub_opens_the_echo_stream_on_subscribe() {
        let (hub, plain, duplex) = echo_hub();
        hub.set_echo_cancel(true);
        assert!(!duplex.is_open(), "nothing opens without a subscriber");
        let _sub = hub.subscribe().unwrap();
        assert!(duplex.is_open() && !plain.is_open());
        assert!(hub.echo_link().is_active());
    }

    #[test]
    fn echo_open_failure_falls_back_to_the_plain_microphone_until_the_conversation_ends() {
        let (hub, plain, duplex) = echo_hub();
        let link = hub.echo_link();
        let sub = hub.subscribe().unwrap();
        duplex.fail_next_open(AudioError::Device("no unit".into()));
        hub.set_echo_cancel(true);
        assert!(link.is_disabled() && !link.is_active());
        assert!(plain.is_open(), "the microphone is never left closed");
        assert_eq!(plain.opens(), 2);
        assert!(plain.push(&ramp(0, CHUNK_SAMPLES)));
        assert!(sub.recv_timeout(Duration::from_secs(2)).is_some());
        assert!(!hub.echo_cancel_possible());
        // Still wanted, but not retried within this conversation.
        hub.set_echo_cancel(true);
        assert_eq!(duplex.opens(), 0);
        // The next conversation tries again.
        hub.set_echo_cancel(false);
        assert!(!link.is_disabled());
        hub.set_echo_cancel(true);
        assert!(link.is_active() && duplex.is_open());
    }

    #[test]
    fn a_dying_echo_stream_is_replaced_by_the_plain_one_without_losing_subscribers() {
        let (hub, plain, duplex) = echo_hub();
        let link = hub.echo_link();
        let sub = hub.subscribe().unwrap();
        hub.set_echo_cancel(true);
        assert!(link.is_active());
        duplex.fail_stream(AudioError::Device("device changed".into()));
        wait_for("fallback to the plain microphone", || {
            plain.opens() == 2 && plain.is_open()
        });
        assert!(!link.is_active() && link.is_disabled());
        assert!(!sub.is_closed());
        assert!(plain.push(&ramp(0, CHUNK_SAMPLES)));
        assert!(sub.recv_timeout(Duration::from_secs(2)).is_some());
    }

    #[test]
    fn echo_is_not_used_with_a_named_input_device() {
        let (hub, plain, duplex) = echo_hub();
        hub.set_device(Some("USB Mic".into()));
        let _sub = hub.subscribe().unwrap();
        hub.set_echo_cancel(true);
        assert!(!hub.echo_cancel_possible());
        assert!(plain.is_open() && duplex.opens() == 0);
        assert!(!hub.echo_link().is_active());
    }

    #[test]
    fn echo_stream_does_not_trip_the_silence_probe() {
        let (hub, _plain, duplex) = echo_hub();
        hub.set_echo_cancel(true);
        let _sub = hub.subscribe().unwrap();
        let t0 = Instant::now();
        for k in 0..40 {
            let end = t0 + samples_to_duration((k + 1) * CHUNK_SAMPLES);
            assert!(duplex.push_at(&[0.0; CHUNK_SAMPLES], end));
        }
        wait_for("chunks", || hub.published() >= 40);
        assert!(!hub.silent_input());
    }

    #[test]
    fn preroll_from_handles_partial_and_empty_rings() {
        let t = Instant::now();
        let mk = |n: usize, end: Instant| MicChunk {
            samples: ramp(0, n).into(),
            end,
        };
        let mut ring = VecDeque::new();
        assert!(preroll_from(&ring, t).is_empty());
        ring.push_back(mk(320, t + Duration::from_millis(20)));
        // `since` exactly at the end of the only chunk: nothing left.
        assert!(preroll_from(&ring, t + Duration::from_millis(20)).is_empty());
        // Half of it.
        assert_eq!(
            preroll_from(&ring, t + Duration::from_millis(10)).len(),
            160
        );
    }
}
