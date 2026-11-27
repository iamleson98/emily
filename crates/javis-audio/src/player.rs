//! Ordered playback queue and cue player.
//!
//! All rodio objects live on one dedicated thread. [`Player`] is a cheap `Clone + Send + Sync`
//! handle that talks to it over a channel. Speech and cues use two separate rodio players on
//! the same mixer, so cues neither clear nor delay the queue.
//!
//! The output stream is **lazy**: it is opened (on the then-configured device, falling back to
//! the default) when the first speech or cue arrives, closed after [`IDLE_CLOSE`] with nothing
//! queued or playing, and dropped when it reports an error (e.g. the device was unplugged) so
//! the next enqueue reopens it. While no stream is open the thread blocks on the channel; it
//! only polls while audio is queued or playing.

use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rodio::buffer::SamplesBuffer;
use rodio::mixer::Mixer;
use rodio::{DeviceSinkBuilder, MixerDeviceSink, Player as RodioPlayer};
use tokio::sync::watch;

use crate::cues::{Cue, synthesize_cue};
use crate::devices::select_output;
use crate::error::AudioError;

/// How often the audio thread checks whether the queue has drained while audio is active.
const POLL: Duration = Duration::from_millis(20);
/// How long the output stream stays open with nothing queued or playing.
const IDLE_CLOSE: Duration = Duration::from_secs(20);

enum Command {
    Append { samples: Vec<f32>, rate: u32 },
    Stop,
    Cue(Cue),
    SetDevice(Option<String>),
    Shutdown,
}

/// How the audio thread should wait for its next command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// No stream is open: block until a command arrives.
    Forever,
    /// Audio is queued or playing: wake periodically to publish drain.
    Poll,
    /// Stream is open but idle: wake when it is time to close it.
    Until(Duration),
}

/// Pure open/idle-close bookkeeping for the output stream; time is passed in.
#[derive(Debug, Default)]
struct StreamLife {
    open: bool,
    idle_since: Option<Instant>,
}

impl StreamLife {
    fn opened(&mut self, now: Instant) {
        self.open = true;
        self.idle_since = Some(now);
    }

    fn closed(&mut self) {
        self.open = false;
        self.idle_since = None;
    }

    /// Record whether audio is `active` (queued or playing) at `now`.
    fn observe(&mut self, now: Instant, active: bool) {
        if !self.open || active {
            self.idle_since = None;
        } else if self.idle_since.is_none() {
            self.idle_since = Some(now);
        }
    }

    /// True when the open stream has been idle for at least `IDLE_CLOSE`.
    fn should_close(&self, now: Instant) -> bool {
        self.open
            && self
                .idle_since
                .is_some_and(|t| now.saturating_duration_since(t) >= IDLE_CLOSE)
    }

    fn wait(&self, now: Instant) -> Wait {
        if !self.open {
            return Wait::Forever;
        }
        match self.idle_since {
            None => Wait::Poll,
            Some(t) => Wait::Until(IDLE_CLOSE.saturating_sub(now.saturating_duration_since(t))),
        }
    }
}

struct Inner {
    tx: Sender<Command>,
    /// Appends sent but not yet handled by the audio thread.
    pending: Arc<AtomicUsize>,
    /// `true` while anything is queued or playing.
    busy: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// Ordered audio playback queue. `Clone + Send + Sync`.
///
/// The audio thread shuts down when the last clone is dropped.
#[derive(Clone)]
pub struct Player {
    inner: Arc<Inner>,
}

impl Player {
    /// Create the player for output device `device` (`None` or an unknown name = default).
    ///
    /// This is cheap and never touches audio hardware: the output stream is opened lazily on
    /// the first [`enqueue`](Self::enqueue) or [`cue`](Self::cue), so it succeeds even when no
    /// output device is present right now.
    pub fn new(device: Option<String>) -> Result<Player, AudioError> {
        let (tx, rx) = mpsc::channel::<Command>();
        let pending = Arc::new(AtomicUsize::new(0));
        let (busy, _) = watch::channel(false);

        let thread_pending = Arc::clone(&pending);
        let thread_busy = busy.clone();
        let handle = thread::Builder::new()
            .name("javis-player".into())
            .spawn(move || audio_thread(device, rx, thread_pending, thread_busy))
            .map_err(|e| AudioError::Thread(e.to_string()))?;

        Ok(Player {
            inner: Arc::new(Inner {
                tx,
                pending,
                busy,
                thread: Some(handle),
            }),
        })
    }

    /// Change the output device used the next time the stream is opened. An idle open stream
    /// is closed immediately; one that is playing finishes on the old device first.
    pub fn set_device(&self, device: Option<String>) {
        let _ = self.inner.tx.send(Command::SetDevice(device));
    }

    /// Queue mono `f32` samples at `sample_rate`; plays after anything already queued.
    pub fn enqueue(&self, samples: Vec<f32>, sample_rate: u32) {
        if samples.is_empty() || sample_rate == 0 {
            return;
        }
        // Order matters: pending is raised before `busy`, and the audio thread only clears
        // `busy` (under the watch lock) while pending is zero.
        self.inner.pending.fetch_add(1, Ordering::SeqCst);
        self.inner.busy.send_replace(true);
        if self
            .inner
            .tx
            .send(Command::Append {
                samples,
                rate: sample_rate,
            })
            .is_err()
        {
            self.inner.pending.fetch_sub(1, Ordering::SeqCst);
            self.inner.busy.send_replace(false);
        }
    }

    /// Stop immediately and clear the queue (barge-in). Does not affect cues.
    pub fn stop(&self) {
        let _ = self.inner.tx.send(Command::Stop);
    }

    /// True while anything is queued or playing.
    pub fn is_busy(&self) -> bool {
        self.inner.pending.load(Ordering::SeqCst) > 0 || *self.inner.busy.borrow()
    }

    /// Resolve when the queue has drained (or [`stop`](Self::stop) cleared it).
    pub async fn wait_idle(&self) {
        let mut rx = self.inner.busy.subscribe();
        // The sender lives as long as `self`, so this only errors if the audio thread died
        // with busy still set, in which case there is nothing left to wait for.
        let _ = rx.wait_for(|busy| !*busy).await;
    }

    /// Play a short synthesized cue without clearing or delaying the queue.
    pub fn cue(&self, cue: Cue) {
        let _ = self.inner.tx.send(Command::Cue(cue));
    }
}

/// An open output stream and its two rodio players.
struct Live {
    /// Keeps the device stream alive.
    _sink: MixerDeviceSink,
    speech: RodioPlayer,
    cues: RodioPlayer,
    /// Set by the stream's error callback (device unplugged, stream died).
    failed: Arc<AtomicBool>,
}

impl Live {
    fn open(device: Option<&str>) -> Result<Live, AudioError> {
        let failed = Arc::new(AtomicBool::new(false));
        let cb_failed = Arc::clone(&failed);
        let dev = select_output(device)?;
        let mut sink = DeviceSinkBuilder::from_device(dev)
            .map_err(|e| AudioError::Device(e.to_string()))?
            .with_error_callback(move |e: cpal::Error| {
                tracing::error!(error = %e, "output stream error; will reopen on next playback");
                cb_failed.store(true, Ordering::SeqCst);
            })
            .open_stream()
            .map_err(|e| AudioError::Device(e.to_string()))?;
        sink.log_on_drop(false);
        let mixer: &Mixer = sink.mixer();
        let speech = RodioPlayer::connect_new(mixer);
        let cues = RodioPlayer::connect_new(mixer);
        Ok(Live {
            _sink: sink,
            speech,
            cues,
            failed,
        })
    }

    fn active(&self) -> bool {
        !self.speech.empty() || !self.cues.empty()
    }
}

struct Engine {
    device: Option<String>,
    live: Option<Live>,
    life: StreamLife,
    pending: Arc<AtomicUsize>,
    busy: watch::Sender<bool>,
}

impl Engine {
    /// Make sure a stream is open, opening it on the current device if needed.
    fn ensure_open(&mut self) -> Option<&Live> {
        if self.live.is_none() {
            match Live::open(self.device.as_deref()) {
                Ok(l) => {
                    tracing::debug!("output stream opened");
                    self.life.opened(Instant::now());
                    self.live = Some(l);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cannot open output device; dropping audio");
                    return None;
                }
            }
        }
        self.live.as_ref()
    }

    fn close(&mut self, why: &str) {
        if self.live.take().is_some() {
            tracing::debug!(reason = why, "output stream closed");
        }
        self.life.closed();
    }

    fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Append { samples, rate } => {
                if let (Some(ch), Some(sr)) = (NonZero::new(1u16), NonZero::new(rate))
                    && let Some(live) = self.ensure_open()
                {
                    live.speech.play();
                    live.speech.append(SamplesBuffer::new(ch, sr, samples));
                }
                self.pending.fetch_sub(1, Ordering::SeqCst);
            }
            Command::Stop => {
                if let Some(live) = &self.live {
                    // rodio 0.23: clear() empties the queue and leaves the player paused.
                    live.speech.clear();
                    live.speech.play();
                }
            }
            Command::Cue(cue) => {
                let (samples, rate) = synthesize_cue(cue);
                if let (Some(ch), Some(sr)) = (NonZero::new(1u16), NonZero::new(rate))
                    && let Some(live) = self.ensure_open()
                {
                    live.cues.play();
                    live.cues.append(SamplesBuffer::new(ch, sr, samples));
                }
            }
            Command::SetDevice(device) => {
                self.device = device;
                if self.live.as_ref().is_some_and(|l| !l.active()) {
                    self.close("device changed");
                }
            }
            Command::Shutdown => return false,
        }
        true
    }

    /// Drop a failed stream, then close an idle one; keeps `busy` truthful.
    fn housekeep(&mut self) {
        if self
            .live
            .as_ref()
            .is_some_and(|l| l.failed.load(Ordering::SeqCst))
        {
            // Whatever was queued on the dead stream is lost; `busy` is republished below.
            self.close("stream error");
        }
        let now = Instant::now();
        let active = self.live.as_ref().is_some_and(Live::active);
        self.life.observe(now, active);
        if self.life.should_close(now) {
            self.close("idle");
        }
        // Publish idle only when nothing is pending and the speech queue is empty. Doing this
        // under the watch lock makes it atomic with respect to `enqueue`.
        if self.live.as_ref().is_none_or(|l| l.speech.empty()) {
            self.busy.send_if_modified(|b| {
                if *b && self.pending.load(Ordering::SeqCst) == 0 {
                    *b = false;
                    true
                } else {
                    false
                }
            });
        }
    }
}

fn audio_thread(
    device: Option<String>,
    rx: mpsc::Receiver<Command>,
    pending: Arc<AtomicUsize>,
    busy: watch::Sender<bool>,
) {
    let mut eng = Engine {
        device,
        live: None,
        life: StreamLife::default(),
        pending,
        busy,
    };
    loop {
        let cmd = match eng.life.wait(Instant::now()) {
            Wait::Forever => match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            },
            wait => {
                let timeout = match wait {
                    Wait::Until(d) => d,
                    _ => POLL,
                };
                match rx.recv_timeout(timeout) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        };
        if let Some(cmd) = cmd
            && !eng.handle(cmd)
        {
            break;
        }
        eng.housekeep();
    }
    eng.close("shutdown");
    // Anything still pending can never play now.
    eng.busy.send_replace(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn closed_stream_blocks_forever() {
        let life = StreamLife::default();
        assert_eq!(life.wait(Instant::now()), Wait::Forever);
        assert!(!life.should_close(Instant::now()));
    }

    #[test]
    fn active_stream_polls() {
        let t0 = Instant::now();
        let mut life = StreamLife::default();
        life.opened(t0);
        life.observe(at(t0, 1), true);
        assert_eq!(life.wait(at(t0, 1)), Wait::Poll);
        assert!(!life.should_close(at(t0, 100)));
    }

    #[test]
    fn idle_stream_closes_after_timeout() {
        let t0 = Instant::now();
        let mut life = StreamLife::default();
        life.opened(t0);
        life.observe(t0, false);
        assert_eq!(
            life.wait(at(t0, 5)),
            Wait::Until(IDLE_CLOSE - Duration::from_secs(5))
        );
        life.observe(at(t0, 19), false);
        assert!(!life.should_close(at(t0, 19)));
        life.observe(at(t0, 20), false);
        assert!(life.should_close(at(t0, 20)));
        life.closed();
        assert_eq!(life.wait(at(t0, 21)), Wait::Forever);
    }

    #[test]
    fn activity_resets_idle_timer_and_reopen_restarts_it() {
        let t0 = Instant::now();
        let mut life = StreamLife::default();
        life.opened(t0);
        life.observe(at(t0, 10), true);
        life.observe(at(t0, 30), false); // idle clock starts at 30, not 0
        assert!(!life.should_close(at(t0, 49)));
        assert!(life.should_close(at(t0, 50)));
        life.closed();
        life.opened(at(t0, 60));
        assert!(!life.should_close(at(t0, 70)));
        assert!(life.should_close(at(t0, 80)));
    }

    #[test]
    fn overdue_wait_saturates_to_zero() {
        let t0 = Instant::now();
        let mut life = StreamLife::default();
        life.opened(t0);
        assert_eq!(life.wait(at(t0, 99)), Wait::Until(Duration::ZERO));
    }

    #[test]
    fn new_is_lazy_and_drop_is_prompt() {
        // No stream is opened, so this works without any output device.
        let p = Player::new(Some("definitely-not-a-device".into())).unwrap();
        assert!(!p.is_busy());
        p.stop();
        p.set_device(None);
        let start = Instant::now();
        drop(p);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn empty_enqueue_is_ignored() {
        let p = Player::new(None).unwrap();
        p.enqueue(Vec::new(), 16_000);
        p.enqueue(vec![0.0; 10], 0);
        assert!(!p.is_busy());
    }

    #[test]
    fn busy_is_cleared_when_thread_exits() {
        let (tx, rx) = mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let (busy, _) = watch::channel(true);
        let b2 = busy.clone();
        let h = thread::spawn(move || audio_thread(None, rx, pending, b2));
        tx.send(Command::Shutdown).unwrap();
        h.join().unwrap();
        assert!(!*busy.borrow());
    }
}
