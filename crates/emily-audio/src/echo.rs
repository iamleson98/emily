//! The link between the microphone hub and the player when echo cancellation is on.
//!
//! macOS cancels the echo of Emily's own voice only for audio that is played through the same
//! Voice-Processing I/O unit that records the microphone. While that unit is running (see
//! [`crate::vpio`]), the player does not use rodio: it queues its samples here and the unit's
//! realtime render callback pulls them out. [`EchoLink`] is the shared state: whether the unit
//! is running, at which sample rate it wants playback, and the two playback lanes (speech and
//! cues).
//!
//! The lanes are written to by the player thread and read by the realtime callback, so reading
//! never blocks and never allocates: the callback uses `try_lock` (silence on contention, which
//! is a one-callback glitch at worst) and hands finished buffers to a pre-sized "spent" list for
//! the writer to free.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::source::lock;

/// Buffers a lane can hold finished-but-not-yet-freed before the callback frees one itself.
const SPENT_CAPACITY: usize = 256;
/// Buffers a lane can queue before the queue itself has to grow (a one-off allocation on the
/// writer's thread).
const QUEUE_CAPACITY: usize = 256;

struct Segment {
    data: Vec<f32>,
    pos: usize,
}

struct LaneState {
    queue: VecDeque<Segment>,
    /// Buffers the callback has finished with; freed by the writer.
    spent: Vec<Vec<f32>>,
}

/// One FIFO of audio, written by a producer and mixed out by the realtime callback.
pub(crate) struct Lane {
    state: Mutex<LaneState>,
    /// Buffers taken out of `state` by the producer, freed outside the lock.
    trash: Mutex<Vec<Vec<f32>>>,
    /// Samples queued and not yet played.
    queued: AtomicUsize,
}

impl Lane {
    fn new() -> Self {
        Self {
            state: Mutex::new(LaneState {
                queue: VecDeque::with_capacity(QUEUE_CAPACITY),
                spent: Vec::with_capacity(SPENT_CAPACITY),
            }),
            trash: Mutex::new(Vec::with_capacity(SPENT_CAPACITY)),
            queued: AtomicUsize::new(0),
        }
    }

    /// Queue `data` after what is already queued (producer side).
    pub(crate) fn push(&self, data: Vec<f32>) {
        if data.is_empty() {
            return;
        }
        let n = data.len();
        let mut trash = lock(&self.trash);
        {
            let mut st = lock(&self.state);
            // Raised under the lock so the callback never sees samples it cannot count.
            self.queued.fetch_add(n, Ordering::SeqCst);
            st.queue.push_back(Segment { data, pos: 0 });
            std::mem::swap(&mut st.spent, &mut *trash);
        }
        // Now freed outside the lock (the swap left `spent` with the emptied, pre-sized list).
        trash.clear();
    }

    /// Drop everything queued (producer side).
    pub(crate) fn clear(&self) {
        let mut trash = lock(&self.trash);
        {
            let mut st = lock(&self.state);
            for seg in st.queue.drain(..) {
                trash.push(seg.data);
            }
            self.queued.store(0, Ordering::SeqCst);
        }
        trash.clear();
    }

    /// Nothing queued.
    pub(crate) fn is_empty(&self) -> bool {
        self.queued.load(Ordering::SeqCst) == 0
    }

    /// Add up to `out.len()` queued samples into `out` (realtime side). Returns how many were
    /// added. Never blocks: on contention nothing is added.
    pub(crate) fn mix_into(&self, out: &mut [f32]) -> usize {
        let Ok(mut st) = self.state.try_lock() else {
            return 0;
        };
        let mut written = 0;
        while written < out.len() {
            let Some(seg) = st.queue.front_mut() else {
                break;
            };
            let take = (seg.data.len() - seg.pos).min(out.len() - written);
            for (o, s) in out[written..written + take]
                .iter_mut()
                .zip(&seg.data[seg.pos..seg.pos + take])
            {
                *o += *s;
            }
            seg.pos += take;
            written += take;
            if seg.pos >= seg.data.len()
                && let Some(done) = st.queue.pop_front()
                && st.spent.len() < st.spent.capacity()
            {
                st.spent.push(done.data);
            }
            // (A finished buffer beyond `spent`'s capacity is freed right here: rare.)
        }
        if written > 0 {
            // Saturating: `clear` may have raced.
            let mut q = self.queued.load(Ordering::SeqCst);
            while let Err(now) = self.queued.compare_exchange_weak(
                q,
                q.saturating_sub(written),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                q = now;
            }
        }
        written
    }
}

/// Buffers whose levels are remembered: at 512 frames a buffer and 48 kHz that is over a second,
/// and still 300 ms with buffers of 32 frames.
const LEVEL_SLOTS: usize = 512;
/// A sample rate to assume before the unit has said which one it runs at.
const DEFAULT_RATE: u32 = 48_000;

/// How loud the playback has been, buffer by buffer: the render callback writes one entry per
/// buffer it fills (an RMS and a frame count), the barge-in detector reads the recent maximum.
/// Lock-free and allocation-free on the writing side. There is one writer; a reader may see an
/// entry that is being replaced, which only blurs a level by one buffer.
struct PlaybackLevel {
    rms: Vec<AtomicU32>,
    frames: Vec<AtomicU32>,
    /// Buffers written so far (a counter, so the reader knows what is new and what is stale).
    count: AtomicU64,
}

impl PlaybackLevel {
    fn new() -> Self {
        Self {
            rms: (0..LEVEL_SLOTS).map(|_| AtomicU32::new(0)).collect(),
            frames: (0..LEVEL_SLOTS).map(|_| AtomicU32::new(0)).collect(),
            count: AtomicU64::new(0),
        }
    }

    /// Record the buffer just filled (realtime side).
    fn publish(&self, out: &[f32]) {
        if out.is_empty() {
            return;
        }
        let sum: f32 = out.iter().map(|s| s * s).sum();
        let rms = (sum / out.len() as f32).sqrt();
        let n = self.count.load(Ordering::Relaxed);
        let slot = (n % LEVEL_SLOTS as u64) as usize;
        self.rms[slot].store(rms.to_bits(), Ordering::Relaxed);
        self.frames[slot].store(out.len() as u32, Ordering::Relaxed);
        self.count.store(n + 1, Ordering::Release);
    }

    /// The loudest buffer (RMS) among the last `window_frames` frames played.
    fn recent_max(&self, window_frames: u64) -> f32 {
        let n = self.count.load(Ordering::Acquire);
        let mut covered = 0u64;
        let mut max = 0.0f32;
        for back in 1..=n.min(LEVEL_SLOTS as u64) {
            let slot = ((n - back) % LEVEL_SLOTS as u64) as usize;
            let rms = f32::from_bits(self.rms[slot].load(Ordering::Relaxed));
            if rms.is_finite() {
                max = max.max(rms);
            }
            covered += u64::from(self.frames[slot].load(Ordering::Relaxed));
            if covered >= window_frames {
                break;
            }
        }
        max
    }
}

/// The two playback lanes: speech (clearable) and cues (mixed on top, never cleared by a stop).
pub(crate) struct Playback {
    pub(crate) speech: Lane,
    pub(crate) cues: Lane,
    level: PlaybackLevel,
}

impl Playback {
    fn new() -> Self {
        Self {
            speech: Lane::new(),
            cues: Lane::new(),
            level: PlaybackLevel::new(),
        }
    }

    /// Fill `out` with the next samples: both lanes mixed, silence where they are empty.
    pub(crate) fn fill(&self, out: &mut [f32]) {
        out.fill(0.0);
        self.speech.mix_into(out);
        if !self.cues.is_empty() {
            self.cues.mix_into(out);
            for s in out.iter_mut() {
                *s = s.clamp(-1.0, 1.0);
            }
        }
        self.level.publish(out);
    }
}

struct LinkInner {
    playback: Playback,
    /// The voice-processing unit is running and playback goes through it.
    active: AtomicBool,
    /// Sample rate the unit wants playback at (valid while active).
    rate: AtomicU32,
    /// The unit failed during this conversation: not tried again until it ends.
    disabled: AtomicBool,
}

/// Shared state between the microphone hub and the player for echo cancellation. Cheap to
/// clone; `Send + Sync`.
#[derive(Clone)]
pub struct EchoLink {
    inner: Arc<LinkInner>,
}

impl Default for EchoLink {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for EchoLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EchoLink")
            .field("active", &self.is_active())
            .field("disabled", &self.is_disabled())
            .finish()
    }
}

impl EchoLink {
    /// A link that is not active.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(LinkInner {
                playback: Playback::new(),
                active: AtomicBool::new(false),
                rate: AtomicU32::new(0),
                disabled: AtomicBool::new(false),
            }),
        }
    }

    /// Is the voice-processing unit running (so playback goes through it and the microphone
    /// has the echo removed)?
    pub fn is_active(&self) -> bool {
        self.inner.active.load(Ordering::Acquire)
    }

    /// Is speech queued or playing through the unit?
    pub fn is_playing(&self) -> bool {
        !self.inner.playback.speech.is_empty()
    }

    /// Did the unit fail during this conversation (it is not tried again until the hub is told
    /// to turn echo cancellation off)?
    pub fn is_disabled(&self) -> bool {
        self.inner.disabled.load(Ordering::Acquire)
    }

    /// The sample rate playback must be queued at while active.
    pub(crate) fn rate(&self) -> u32 {
        self.inner.rate.load(Ordering::Acquire)
    }

    pub(crate) fn set_rate(&self, rate: u32) {
        self.inner.rate.store(rate, Ordering::Release);
    }

    /// The loudest (RMS) the playback was over the last `window`: what the speakers did lately,
    /// including the acoustic delay and the room's tail. Zero before anything played.
    pub(crate) fn recent_playback_rms(&self, window: Duration) -> f32 {
        let rate = match self.rate() {
            0 => DEFAULT_RATE,
            r => r,
        };
        let frames = (window.as_secs_f64() * f64::from(rate)).ceil() as u64;
        self.inner.playback.level.recent_max(frames.max(1))
    }

    pub(crate) fn playback(&self) -> &Playback {
        &self.inner.playback
    }

    /// The unit started: drop whatever stale audio was queued, then accept playback.
    pub(crate) fn activate(&self) {
        self.inner.playback.speech.clear();
        self.inner.playback.cues.clear();
        self.inner.active.store(true, Ordering::Release);
    }

    /// The unit stopped: playback goes back to the normal output; what was queued is lost.
    pub(crate) fn deactivate(&self) {
        self.inner.active.store(false, Ordering::Release);
        self.inner.playback.speech.clear();
        self.inner.playback.cues.clear();
    }

    pub(crate) fn set_disabled(&self, disabled: bool) {
        self.inner.disabled.store(disabled, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(pb: &Playback, n: usize) -> Vec<f32> {
        let mut out = vec![9.0; n];
        pb.fill(&mut out);
        out
    }

    #[test]
    fn fill_drains_in_order_and_pads_with_silence() {
        let pb = Playback::new();
        pb.speech.push(vec![0.1, 0.2, 0.3]);
        pb.speech.push(vec![0.4, 0.5]);
        assert!(!pb.speech.is_empty());
        assert_eq!(fill(&pb, 4), vec![0.1, 0.2, 0.3, 0.4]);
        assert!(!pb.speech.is_empty());
        // One sample left, then silence (the callback's buffer is never left unwritten).
        assert_eq!(fill(&pb, 3), vec![0.5, 0.0, 0.0]);
        assert!(pb.speech.is_empty());
        assert_eq!(fill(&pb, 2), vec![0.0, 0.0]);
    }

    #[test]
    fn clear_drops_speech_but_not_cues() {
        let pb = Playback::new();
        pb.speech.push(vec![0.5; 100]);
        pb.cues.push(vec![0.25; 10]);
        pb.speech.clear();
        assert!(pb.speech.is_empty());
        let out = fill(&pb, 12);
        assert!(out[..10].iter().all(|&s| (s - 0.25).abs() < 1e-6));
        assert!(out[10..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn cues_mix_on_top_of_speech_and_clip() {
        let pb = Playback::new();
        pb.speech.push(vec![0.5, 0.5, 0.9]);
        pb.cues.push(vec![0.25, 0.25, 0.5]);
        let out = fill(&pb, 3);
        assert!((out[0] - 0.75).abs() < 1e-6);
        assert!((out[2] - 1.0).abs() < 1e-6, "clamped: {}", out[2]);
    }

    #[test]
    fn busy_flag_follows_the_queue() {
        let link = EchoLink::new();
        assert!(!link.is_playing());
        link.playback().speech.push(vec![0.1; 8]);
        assert!(link.is_playing());
        let mut out = [0.0; 8];
        link.playback().fill(&mut out);
        assert!(!link.is_playing());
    }

    #[test]
    fn contention_gives_silence_not_a_block() {
        let pb = Playback::new();
        pb.speech.push(vec![0.7; 4]);
        let held = lock(&pb.speech.state);
        // The writer holds the lock: the callback must return at once with silence.
        assert_eq!(fill(&pb, 4), vec![0.0; 4]);
        drop(held);
        // Nothing was consumed.
        assert_eq!(fill(&pb, 4), vec![0.7; 4]);
    }

    #[test]
    fn many_buffers_are_recycled_without_loss() {
        let pb = Playback::new();
        let mut expected = 0usize;
        for i in 0..1000 {
            let n = 1 + i % 7;
            pb.speech.push(vec![0.1; n]);
            expected += n;
            let mut out = vec![0.0; 5];
            let got = pb.speech.mix_into(&mut out);
            expected -= got;
        }
        let mut out = vec![0.0; expected + 10];
        assert_eq!(pb.speech.mix_into(&mut out), expected);
        assert!(pb.speech.is_empty());
    }

    #[test]
    fn recent_playback_level_is_the_maximum_over_the_window() {
        let link = EchoLink::new();
        link.set_rate(1000);
        assert_eq!(link.recent_playback_rms(Duration::from_millis(300)), 0.0);
        let mut quiet = vec![0.0; 100];
        // 100 frames at 1 kHz = 100 ms per buffer: loud, then quiet, quiet, quiet.
        link.playback().speech.push(vec![0.4; 100]);
        link.playback().fill(&mut quiet);
        for _ in 0..3 {
            link.playback().fill(&mut quiet);
        }
        // The last 300 ms are all quiet again; the loud buffer is 400 ms ago.
        assert!(link.recent_playback_rms(Duration::from_millis(300)) < 1e-6);
        // A longer window still sees it.
        let seen = link.recent_playback_rms(Duration::from_millis(500));
        assert!((seen - 0.4).abs() < 1e-5, "{seen}");
    }

    #[test]
    fn many_buffers_do_not_confuse_the_level_history() {
        let link = EchoLink::new();
        link.set_rate(1000);
        let mut out = vec![0.0; 10];
        link.playback().speech.push(vec![0.2; 10]);
        link.playback().fill(&mut out);
        for _ in 0..(LEVEL_SLOTS * 2) {
            link.playback().fill(&mut out);
        }
        assert_eq!(link.recent_playback_rms(Duration::from_secs(60)), 0.0);
    }

    #[test]
    fn activate_and_deactivate_flush_the_queues() {
        let link = EchoLink::new();
        link.playback().speech.push(vec![0.1; 8]);
        link.activate();
        assert!(link.is_active());
        assert!(!link.is_playing(), "stale audio is dropped on activation");
        link.playback().speech.push(vec![0.1; 8]);
        link.deactivate();
        assert!(!link.is_active());
        assert!(!link.is_playing());
    }
}
