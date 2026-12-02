//! The raw input stream: cpal on its own thread, a realtime-safe callback, and the
//! [`InputSource`] seam that lets tests (and [`crate::MicHub`]) run without hardware.
//!
//! cpal's `Stream` is `!Send`, so it is created, played and dropped on a dedicated thread. Its
//! realtime callback downmixes to mono into recycled, pre-sized buffers, accumulates them into
//! fixed ~20 ms chunks and hands those over through a bounded channel: no allocation, no locks,
//! no blocking. When the consumer falls behind (no free buffer) audio is dropped and counted.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};

use crate::devices::select_input_avoiding;
use crate::error::AudioError;

/// Number of recycled chunks; bounds buffered audio to `POOL * 20 ms` (2.5 s).
pub(crate) const POOL: usize = 128;
/// How long opening a device may take before it is reported as not responding.
pub(crate) const READY_TIMEOUT: Duration = Duration::from_secs(3);
/// Per-thread budget for joining a worker on stop.
pub(crate) const JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Lock a mutex, ignoring poisoning (the guarded data stays consistent: every critical
/// section in this crate is a handful of plain assignments).
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Mono audio at the device sample rate, stamped with the time its last frame was captured.
pub(crate) struct RawChunk {
    pub samples: Vec<f32>,
    pub end: Instant,
}

/// Which input to open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DeviceSelection {
    /// Device name; `None` (or an unknown name) means the default input.
    pub device: Option<String>,
    /// Substitute a non-Bluetooth microphone for a Bluetooth one.
    pub avoid_bluetooth: bool,
}

/// An error raised on the audio thread after the stream was running.
#[derive(Default)]
pub(crate) struct Failure {
    flag: AtomicBool,
    error: Mutex<Option<AudioError>>,
}

impl Failure {
    pub(crate) fn set(&self, e: AudioError) {
        let mut slot = lock(&self.error);
        if slot.is_none() {
            *slot = Some(e);
        }
        self.flag.store(true, Ordering::Release);
    }

    /// The pending error, if one was raised since the last call.
    pub(crate) fn take(&self) -> Option<AudioError> {
        if !self.flag.load(Ordering::Acquire) {
            return None;
        }
        self.flag.store(false, Ordering::Release);
        lock(&self.error).take()
    }
}

/// An open input stream: the receiving side plus a guard whose drop stops the stream.
pub(crate) struct InputStream {
    pub rate: u32,
    /// Name of the device actually opened.
    pub device: String,
    /// The device is Bluetooth.
    pub bluetooth: bool,
    /// A Bluetooth device was swapped for another microphone.
    pub avoided_bluetooth: bool,
    pub rx: Receiver<RawChunk>,
    /// Return emptied buffers here so the callback can reuse them.
    pub free_tx: SyncSender<Vec<f32>>,
    /// Chunks the callback had to drop because no buffer was free.
    pub overruns: Arc<AtomicU64>,
    pub failure: Arc<Failure>,
    /// Dropping this stops the stream and releases the device.
    pub guard: Box<dyn Send + Sync>,
}

/// Something that can open an input stream. The real one is [`CpalSource`].
pub(crate) trait InputSource: Send + Sync + 'static {
    fn open(&self, selection: &DeviceSelection) -> Result<InputStream, AudioError>;
}

/// Lets only one opener thread exist at a time.
///
/// When CoreAudio stops answering, an opener thread blocks inside `build_stream` for good.
/// Without this gate every retry added another stuck thread (840 of them overnight). The
/// ticket lives inside the opener thread, so the gate stays shut for as long as that thread
/// does, even after `open` gave up waiting for it.
#[derive(Debug)]
pub(crate) struct OpenerGate {
    busy: AtomicBool,
}

/// Proof that the holder is the one opener thread; dropping it opens the gate again.
pub(crate) struct OpenerTicket {
    gate: &'static OpenerGate,
}

impl OpenerGate {
    /// A new, open gate.
    pub(crate) const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
        }
    }

    /// Take the gate, or `None` when an earlier opener thread is still alive.
    pub(crate) fn try_enter(&'static self) -> Option<OpenerTicket> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| OpenerTicket { gate: self })
    }
}

impl Drop for OpenerTicket {
    fn drop(&mut self) {
        self.gate.busy.store(false, Ordering::Release);
    }
}

/// The one gate for real microphone openers.
static OPENER: OpenerGate = OpenerGate::new();

/// The real microphone via cpal.
pub(crate) struct CpalSource;

impl InputSource for CpalSource {
    fn open(&self, selection: &DeviceSelection) -> Result<InputStream, AudioError> {
        let Some(ticket) = OPENER.try_enter() else {
            return Err(AudioError::Device(format!(
                "an earlier attempt to open the microphone is still stuck; {} (check \
                     System Settings → Sound → Input, or restart coreaudiod)",
                crate::error::UNRESPONSIVE
            )));
        };
        let (data_tx, data_rx) = mpsc::sync_channel::<RawChunk>(POOL);
        let (free_tx, free_rx) = mpsc::sync_channel::<Vec<f32>>(POOL);
        let overruns = Arc::new(AtomicU64::new(0));
        let failure = Arc::new(Failure::default());
        let (ready_tx, ready_rx) = mpsc::channel::<Result<StreamInfo, AudioError>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let selection = selection.clone();
        let pool_tx = free_tx.clone();
        let stream_overruns = Arc::clone(&overruns);
        let stream_failure = Arc::clone(&failure);
        let thread = thread::Builder::new()
            .name("emily-mic-stream".into())
            .spawn(move || {
                // Held while `build_stream` runs, however long it blocks, and released as
                // soon as it returns: a running stream must not stop other streams opening.
                let built = build_stream(
                    &selection,
                    data_tx,
                    free_rx,
                    &pool_tx,
                    stream_overruns,
                    stream_failure,
                );
                drop(ticket);
                match built {
                    Ok((stream, info)) => {
                        let _ = ready_tx.send(Ok(info));
                        // Park until `stop_tx` is dropped or signalled, then drop the stream
                        // on this thread.
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| AudioError::Thread(e.to_string()))?;
        let guard = StreamGuard {
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        };
        // On error the guard is dropped here: it makes a late-starting stream thread exit and
        // reaps it (or detaches it if CoreAudio is wedged).
        let info = wait_ready(&ready_rx, READY_TIMEOUT)?;
        Ok(InputStream {
            rate: info.rate,
            device: info.device,
            bluetooth: info.bluetooth,
            avoided_bluetooth: info.avoided_bluetooth,
            rx: data_rx,
            free_tx,
            overruns,
            failure,
            guard: Box::new(guard),
        })
    }
}

struct StreamInfo {
    rate: u32,
    device: String,
    bluetooth: bool,
    avoided_bluetooth: bool,
}

/// Stops the stream thread (dropping the cpal stream on it) when dropped.
struct StreamGuard {
    stop_tx: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        drop(self.stop_tx.take());
        if let Some(h) = self.thread.take() {
            join_timeout(h, JOIN_TIMEOUT, "microphone stream");
        }
    }
}

/// Wait up to `timeout` for the stream thread's ready signal.
pub(crate) fn wait_ready<T>(
    rx: &Receiver<Result<T, AudioError>>,
    timeout: Duration,
) -> Result<T, AudioError> {
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(RecvTimeoutError::Timeout) => Err(AudioError::Device(format!(
            "timed out after {}s opening the microphone; {} (check System Settings → Sound → \
             Input, or restart coreaudiod)",
            timeout.as_secs_f32(),
            crate::error::UNRESPONSIVE
        ))),
        Err(RecvTimeoutError::Disconnected) => Err(AudioError::Thread(
            "microphone stream thread exited early".into(),
        )),
    }
}

/// Join `handle`, giving up after `timeout`. A thread that has not finished by then is
/// detached (dropping its handle) with an error log, and `None` is returned. `None` is also
/// returned if the thread panicked.
pub(crate) fn join_timeout<T>(handle: JoinHandle<T>, timeout: Duration, what: &str) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            tracing::error!(
                thread = what,
                ?timeout,
                "thread did not stop in time; detaching it"
            );
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
    handle.join().ok()
}

// ---------------------------------------------------------------------------------------
// Realtime callback
// ---------------------------------------------------------------------------------------

/// Sample types we accept from cpal, converted to `f32` in [-1, 1].
pub(crate) trait ToF32: Copy {
    fn to_f32(self) -> f32;
}
impl ToF32 for f32 {
    fn to_f32(self) -> f32 {
        self
    }
}
impl ToF32 for i16 {
    fn to_f32(self) -> f32 {
        f32::from(self) / 32_768.0
    }
}
impl ToF32 for u16 {
    fn to_f32(self) -> f32 {
        (f32::from(self) - 32_768.0) / 32_768.0
    }
}
impl ToF32 for i32 {
    fn to_f32(self) -> f32 {
        self as f32 / 2_147_483_648.0
    }
}

/// Frames per handed-over chunk at `rate`: 20 ms.
pub(crate) fn chunk_frames(rate: u32) -> usize {
    (rate as usize / 50).max(1)
}

/// Realtime-safe callback body: downmix `data`, accumulate it into fixed-size chunks taken from
/// a pool of recycled buffers and hand each full chunk over. Never allocates (buffers have
/// capacity `chunk_frames`) and never blocks.
pub(crate) struct Downmixer {
    channels: usize,
    rate: u32,
    chunk_frames: usize,
    cur: Vec<f32>,
    data_tx: SyncSender<RawChunk>,
    free_rx: Receiver<Vec<f32>>,
    overruns: Arc<AtomicU64>,
}

impl Downmixer {
    pub(crate) fn new(
        channels: usize,
        rate: u32,
        data_tx: SyncSender<RawChunk>,
        free_rx: Receiver<Vec<f32>>,
        overruns: Arc<AtomicU64>,
    ) -> Self {
        let chunk_frames = chunk_frames(rate);
        Self {
            channels: channels.max(1),
            rate,
            chunk_frames,
            cur: Vec::with_capacity(chunk_frames),
            data_tx,
            free_rx,
            overruns,
        }
    }

    pub(crate) fn process<T: ToF32>(&mut self, data: &[T]) {
        // The callback hands us audio that has just been captured, so "now" is the time of the
        // buffer's last frame; earlier frames are earlier by their distance from the end.
        let now = Instant::now();
        let total_frames = data.len() / self.channels;
        let inv = 1.0 / self.channels as f32;
        for (i, frame) in data.chunks_exact(self.channels).enumerate() {
            self.cur
                .push(frame.iter().map(|s| s.to_f32()).sum::<f32>() * inv);
            if self.cur.len() == self.chunk_frames {
                let behind = (total_frames - i - 1) as f64 / f64::from(self.rate);
                let end = now
                    .checked_sub(Duration::from_secs_f64(behind))
                    .unwrap_or(now);
                self.flush(end);
            }
        }
    }

    fn flush(&mut self, end: Instant) {
        let Ok(fresh) = self.free_rx.try_recv() else {
            // No free buffer: the consumer is behind. Drop this chunk and reuse the buffer.
            self.overruns.fetch_add(1, Ordering::Relaxed);
            self.cur.clear();
            return;
        };
        let samples = std::mem::replace(&mut self.cur, fresh);
        match self.data_tx.try_send(RawChunk { samples, end }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                // Capacity equals the pool size so Full cannot happen; Disconnected means we
                // are shutting down.
                self.overruns.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Does this stream error end the stream? A buffer underrun/overrun (xrun) is only a glitch:
/// cpal documents that the stream keeps running.
fn is_fatal_stream_error(kind: cpal::ErrorKind) -> bool {
    !matches!(kind, cpal::ErrorKind::Xrun)
}

fn build_stream(
    selection: &DeviceSelection,
    data_tx: SyncSender<RawChunk>,
    free_rx: Receiver<Vec<f32>>,
    pool_tx: &SyncSender<Vec<f32>>,
    overruns: Arc<AtomicU64>,
    failure: Arc<Failure>,
) -> Result<(cpal::Stream, StreamInfo), AudioError> {
    let picked = select_input_avoiding(selection.device.as_deref(), selection.avoid_bluetooth)?;
    let device = picked.device;
    let supported = device
        .default_input_config()
        .map_err(|e| AudioError::from_cpal(&e, true))?;
    let rate = supported.sample_rate();
    let channels = usize::from(supported.channels().max(1));
    let format = supported.sample_format();
    let config = supported.config();

    for _ in 0..POOL {
        // Cannot fail: the channel has capacity POOL and its receiver is alive.
        let _ = pool_tx.try_send(Vec::with_capacity(chunk_frames(rate)));
    }
    let mut mixer = Downmixer::new(channels, rate, data_tx, free_rx, overruns);
    let on_err = move |e: cpal::Error| {
        if !is_fatal_stream_error(e.kind()) {
            // A glitch; the stream keeps running (a truly dead stream is caught by the hub's
            // stall check). Closing the microphone for it cost the wake word 30 s.
            tracing::debug!(error = %e, "input stream glitch; keeping the stream");
            return;
        }
        tracing::error!(error = %e, "input stream error");
        failure.set(AudioError::from_cpal(&e, true));
    };

    let stream = match format {
        cpal::SampleFormat::F32 => device.build_input_stream(
            config,
            move |d: &[f32], _: &cpal::InputCallbackInfo| mixer.process(d),
            on_err,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            config,
            move |d: &[i16], _: &cpal::InputCallbackInfo| mixer.process(d),
            on_err,
            None,
        ),
        cpal::SampleFormat::U16 => device.build_input_stream(
            config,
            move |d: &[u16], _: &cpal::InputCallbackInfo| mixer.process(d),
            on_err,
            None,
        ),
        cpal::SampleFormat::I32 => device.build_input_stream(
            config,
            move |d: &[i32], _: &cpal::InputCallbackInfo| mixer.process(d),
            on_err,
            None,
        ),
        other => {
            return Err(AudioError::Device(format!(
                "unsupported input sample format: {other}"
            )));
        }
    }
    .map_err(|e| AudioError::from_cpal(&e, true))?;

    stream.play().map_err(|e| AudioError::from_cpal(&e, true))?;
    Ok((
        stream,
        StreamInfo {
            rate,
            device: picked.name,
            bluetooth: picked.bluetooth,
            avoided_bluetooth: picked.avoided_bluetooth,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_opener_at_a_time_until_its_ticket_is_dropped() {
        static GATE: OpenerGate = OpenerGate::new();
        let first = GATE.try_enter().expect("the gate starts open");
        assert!(GATE.try_enter().is_none(), "a second opener is refused");
        assert!(GATE.try_enter().is_none(), "and again");
        drop(first);
        assert!(GATE.try_enter().is_some(), "the gate reopens afterwards");
    }

    #[test]
    fn a_ticket_released_after_the_build_lets_a_second_stream_open_while_the_first_runs() {
        static GATE: OpenerGate = OpenerGate::new();
        // Each "stream" holds the ticket while building, drops it, then stays open.
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let stop_rx = Arc::new(Mutex::new(stop_rx));
        let mut opened = Vec::new();
        for _ in 0..2 {
            let ticket = GATE.try_enter().expect("the gate is free between builds");
            let (up_tx, up_rx) = mpsc::channel::<()>();
            let stop_rx = Arc::clone(&stop_rx);
            opened.push((
                thread::spawn(move || {
                    drop(ticket); // build_stream returned
                    let _ = up_tx.send(());
                    let _ = lock(&stop_rx).recv_timeout(Duration::from_secs(5));
                }),
                up_rx,
            ));
            // Wait until it is "open" (running) before the next one starts.
            opened[opened.len() - 1]
                .1
                .recv_timeout(Duration::from_secs(2))
                .expect("stream is up");
        }
        drop(stop_tx);
        for (h, _) in opened {
            h.join().expect("thread ends");
        }
    }

    #[test]
    fn a_stuck_opener_thread_keeps_the_gate_shut_until_it_ends() {
        static GATE: OpenerGate = OpenerGate::new();
        let ticket = GATE.try_enter().expect("open");
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let h = thread::spawn(move || {
            let _ticket = ticket;
            let _ = release_rx.recv();
        });
        assert!(GATE.try_enter().is_none());
        drop(release_tx);
        h.join().expect("thread ends");
        assert!(GATE.try_enter().is_some());
    }

    #[test]
    fn wait_ready_times_out_with_clear_error() {
        let (tx, rx) = mpsc::channel::<Result<u32, AudioError>>();
        let start = Instant::now();
        let err = wait_ready(&rx, Duration::from_millis(50)).unwrap_err();
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(
            matches!(err, AudioError::Device(ref m) if m.contains("timed out")),
            "{err}"
        );
        drop(tx);
    }

    #[test]
    fn wait_ready_passes_through_result_and_disconnect() {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(48_000)).unwrap();
        assert_eq!(wait_ready(&rx, Duration::from_secs(1)).unwrap(), 48_000);
        tx.send(Err(AudioError::PermissionDenied)).unwrap();
        assert!(matches!(
            wait_ready(&rx, Duration::from_secs(1)),
            Err(AudioError::PermissionDenied)
        ));
        drop(tx);
        assert!(matches!(
            wait_ready(&rx, Duration::from_secs(1)),
            Err(AudioError::Thread(_))
        ));
    }

    #[test]
    fn join_timeout_returns_value_of_finished_thread() {
        let h = thread::spawn(|| 7);
        assert_eq!(join_timeout(h, Duration::from_secs(2), "test"), Some(7));
        let h = thread::spawn(|| {
            thread::sleep(Duration::from_millis(30));
            8
        });
        assert_eq!(join_timeout(h, Duration::from_secs(2), "test"), Some(8));
    }

    #[test]
    fn join_timeout_detaches_stuck_thread() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let h = thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let start = Instant::now();
        assert_eq!(join_timeout(h, Duration::from_millis(100), "stuck"), None);
        let took = start.elapsed();
        assert!(
            took >= Duration::from_millis(100) && took < Duration::from_secs(1),
            "{took:?}"
        );
        drop(release_tx); // let the detached thread finish
    }

    #[test]
    fn join_timeout_none_on_panic() {
        let h = thread::spawn(|| -> u8 { panic!("boom") });
        assert_eq!(join_timeout(h, Duration::from_secs(2), "panicky"), None);
    }

    fn mixer(
        channels: usize,
        rate: u32,
        pool: usize,
    ) -> (Downmixer, Receiver<RawChunk>, Arc<AtomicU64>) {
        let (data_tx, data_rx) = mpsc::sync_channel(8);
        let (free_tx, free_rx) = mpsc::sync_channel(8);
        for _ in 0..pool {
            free_tx
                .send(Vec::with_capacity(chunk_frames(rate)))
                .unwrap();
        }
        let overruns = Arc::new(AtomicU64::new(0));
        let m = Downmixer::new(channels, rate, data_tx, free_rx, Arc::clone(&overruns));
        (m, data_rx, overruns)
    }

    #[test]
    fn downmixer_averages_channels_into_fixed_chunks_without_realloc() {
        // 100 Hz stereo: a 20 ms chunk is 2 frames.
        let (mut d, rx, overruns) = mixer(2, 100, 3);
        // 3 frames: one full chunk, one frame carried over.
        d.process(&[0.5f32, -0.5, 1.0, 0.0, 0.25, 0.25]);
        let first = rx.try_recv().unwrap();
        assert_eq!(first.samples, vec![0.0, 0.5]);
        assert_eq!(first.samples.capacity(), chunk_frames(100));
        assert!(rx.try_recv().is_err(), "a partial chunk is not handed over");
        // The carried-over frame completes with the next callback.
        d.process(&[0.75f32, 0.75]);
        assert_eq!(rx.try_recv().unwrap().samples, vec![0.25, 0.75]);
        assert_eq!(overruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn only_glitches_keep_the_stream_open() {
        assert!(!is_fatal_stream_error(cpal::ErrorKind::Xrun));
        for kind in [
            cpal::ErrorKind::DeviceNotAvailable,
            cpal::ErrorKind::PermissionDenied,
            cpal::ErrorKind::DeviceChanged,
        ] {
            assert!(is_fatal_stream_error(kind), "{kind:?}");
        }
    }

    #[test]
    fn downmixer_counts_overruns_when_the_pool_is_exhausted() {
        let (mut d, rx, overruns) = mixer(1, 100, 1);
        d.process(&[0.1f32, 0.1]); // takes the only pooled buffer
        assert!(rx.try_recv().is_ok());
        d.process(&[0.1f32, 0.1]); // nothing left: dropped and counted
        assert!(rx.try_recv().is_err());
        assert_eq!(overruns.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn downmixer_stamps_chunks_by_their_distance_from_the_end_of_the_buffer() {
        // 1 kHz mono: a chunk is 20 frames = 20 ms. A 60-frame callback yields 3 chunks whose
        // end times are 40, 20 and 0 ms before "now".
        let (mut d, rx, _) = mixer(1, 1000, 8);
        let before = Instant::now();
        d.process(&[0.0f32; 60]);
        let after = Instant::now();
        let ends: Vec<Instant> = (0..3).map(|_| rx.try_recv().unwrap().end).collect();
        let step = Duration::from_millis(20);
        let close = |a: Duration, b: Duration| a.abs_diff(b) < Duration::from_micros(1);
        assert!(close(ends[1] - ends[0], step));
        assert!(close(ends[2] - ends[1], step));
        assert!(ends[2] >= before && ends[2] <= after);
    }

    #[test]
    fn sample_conversions() {
        assert_eq!(i16::MIN.to_f32(), -1.0);
        assert_eq!(0u16.to_f32(), -1.0);
        assert_eq!(32_768u16.to_f32(), 0.0);
    }

    #[test]
    fn failure_keeps_the_first_error_and_is_taken_once() {
        let f = Failure::default();
        assert!(f.take().is_none());
        f.set(AudioError::PermissionDenied);
        f.set(AudioError::NoInputDevice);
        assert!(matches!(f.take(), Some(AudioError::PermissionDenied)));
        assert!(f.take().is_none());
    }
}
