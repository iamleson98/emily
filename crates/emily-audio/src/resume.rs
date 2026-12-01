//! Noticing that the user carries on talking while nothing plays yet.
//!
//! After a fast end of turn Emily has stopped recording but has not started to answer, so the
//! microphone is quiet and the user may still be mid-thought. [`ResumeWatcher`] listens for
//! speech starting in that gap. It is the barge-in detector with its playback side switched
//! off: nothing plays, so there is no echo to discount and no warm-up, and neither the echo
//! canceller nor a playback link is needed. The voice gate applies as it does everywhere, so a
//! television does not count as the user.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::barge::{BargeInDetector, POLL, WatcherThread};
use crate::error::AudioError;
use crate::hub::{MicChunk, MicHub, MicSubscription};
use crate::vad::{EarshotClassifier, SpeechClassifier};
use crate::voice::VoiceGate;

/// How long after `speech_by` the watcher still examines audio: speech that starts in time is
/// only confirmed after the detector has smoothed it (350 ms, and up to about a second more when
/// a voice gate has to judge whose voice it is).
const DETECTION_LAG: Duration = Duration::from_millis(1500);

/// The user started talking again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeechStart {
    /// Where a recording of their words should start (a little before the speech began).
    pub at: Instant,
    /// How much smoothed speech was heard before this was raised.
    pub speech_ms: u32,
}

/// A background thread that raises one [`SpeechStart`] when the user starts talking, and stops
/// by itself afterwards. Stops when dropped.
pub struct ResumeWatcher {
    _thread: WatcherThread,
}

impl ResumeWatcher {
    /// Subscribe to `hub` (which is open: the recording that just ended was made from it) and
    /// call `on_speech` once when the user starts talking. The watcher gives up on its own
    /// when speech that began by `speech_by` could no longer be confirmed, or as soon as
    /// `still_wanted` returns `false`. With a `voice` gate, speech judged to be another voice
    /// does not count.
    pub fn start(
        hub: &MicHub,
        voice: Option<VoiceGate>,
        speech_by: Instant,
        still_wanted: impl Fn() -> bool + Send + 'static,
        on_speech: impl FnOnce(SpeechStart) + Send + 'static,
    ) -> Result<Self, AudioError> {
        let sub = hub.subscribe()?;
        Self::start_with(
            sub,
            EarshotClassifier::new(),
            voice,
            speech_by,
            still_wanted,
            on_speech,
        )
    }

    fn start_with<C: SpeechClassifier + Send + 'static>(
        sub: MicSubscription,
        classifier: C,
        voice: Option<VoiceGate>,
        speech_by: Instant,
        still_wanted: impl Fn() -> bool + Send + 'static,
        on_speech: impl FnOnce(SpeechStart) + Send + 'static,
    ) -> Result<Self, AudioError> {
        let thread = WatcherThread::spawn("emily-resume", move |stop| {
            let mut detector = BargeInDetector::with_voice(classifier, voice).without_warmup();
            let give_up = speech_by + DETECTION_LAG;
            while !stop.load(Ordering::Acquire) {
                let chunk = sub.recv_timeout(POLL);
                let now = chunk.as_ref().map_or_else(Instant::now, |c| c.end);
                if now > give_up || !still_wanted() {
                    return;
                }
                let Some(MicChunk { samples, end }) = chunk else {
                    if sub.is_closed() {
                        return;
                    }
                    continue;
                };
                if let Some(found) = detector.feed(&samples, end, true, 0.0) {
                    on_speech(SpeechStart {
                        at: found.at,
                        speech_ms: found.speech_ms,
                    });
                    return;
                }
            }
        })?;
        Ok(Self { _thread: thread })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::hub::MicFeeder;
    use crate::voice::SpeakerScorer;

    /// "Speech" is any frame whose first sample is non-zero.
    struct Marker;
    impl SpeechClassifier for Marker {
        fn is_speech(&mut self, frame: &[f32]) -> bool {
            frame[0] != 0.0
        }
    }

    /// Scores loud audio (the "video") as someone else and quiet audio (the "user") as the user.
    struct Loud;
    impl SpeakerScorer for Loud {
        fn score(&self, samples: &[f32]) -> Option<f32> {
            let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            Some(if peak > 0.35 { 0.1 } else { 0.8 })
        }
    }

    const USER: f32 = 0.2;
    const VIDEO: f32 = 0.5;
    const CHUNK_MS: u32 = 20;

    /// A hub fed by hand, a watcher on it, and what the watcher reported.
    struct Rig {
        feeder: MicFeeder,
        t0: Instant,
        pushed_ms: u32,
        found: Receiver<SpeechStart>,
        _probe: MicSubscription,
        _watcher: ResumeWatcher,
    }

    impl Rig {
        fn new(
            voice: Option<VoiceGate>,
            speech_by_ms: u64,
            wanted: impl Fn() -> bool + Send + 'static,
        ) -> Self {
            let (hub, feeder) = MicHub::with_feeder(16_000);
            let probe = hub.subscribe().unwrap();
            let t0 = Instant::now();
            let (tx, found) = mpsc::channel();
            let watcher = ResumeWatcher::start_with(
                hub.subscribe().unwrap(),
                Marker,
                voice,
                t0 + Duration::from_millis(speech_by_ms),
                wanted,
                move |s| {
                    let _ = tx.send(s);
                },
            )
            .unwrap();
            Self {
                feeder,
                t0,
                pushed_ms: 0,
                found,
                _probe: probe,
                _watcher: watcher,
            }
        }

        /// Feed `ms` of audio at `level` (0 is silence), stamped on a clock starting at `t0`.
        fn feed(&mut self, ms: u32, level: f32) {
            for _ in 0..ms / CHUNK_MS {
                self.pushed_ms += CHUNK_MS;
                let end = self.t0 + Duration::from_millis(u64::from(self.pushed_ms));
                assert!(self.feeder.push_at(&[level; 320], end));
            }
        }

        fn heard(&self) -> Option<SpeechStart> {
            self.found.recv_timeout(Duration::from_millis(500)).ok()
        }
    }

    #[test]
    fn speech_after_a_quiet_spell_is_reported_with_its_real_start() {
        let mut rig = Rig::new(None, 2_500, || true);
        rig.feed(600, 0.0);
        rig.feed(1_000, USER);
        let found = rig.heard().expect("the user's speech is noticed");
        let began = rig.t0 + Duration::from_millis(600);
        assert!(found.speech_ms >= 350);
        // A little before the speech began, so the first word is in the recording.
        assert!(found.at < began && began - found.at <= Duration::from_millis(300));
    }

    #[test]
    fn speech_from_the_very_first_chunk_is_not_lost_to_a_warm_up() {
        let mut rig = Rig::new(None, 2_500, || true);
        rig.feed(1_000, USER);
        let found = rig.heard().expect("noticed");
        assert!(found.at <= rig.t0 + Duration::from_millis(100), "{found:?}");
    }

    #[test]
    fn nothing_is_reported_once_the_watcher_is_no_longer_wanted() {
        let wanted = Arc::new(AtomicBool::new(true));
        let mut rig = Rig::new(None, 2_500, {
            let wanted = Arc::clone(&wanted);
            move || wanted.load(Ordering::SeqCst)
        });
        rig.feed(200, 0.0);
        wanted.store(false, Ordering::SeqCst); // Emily started to speak
        rig.feed(1_000, USER);
        assert!(rig.heard().is_none());
    }

    #[test]
    fn nothing_is_reported_for_speech_that_starts_after_the_window() {
        let mut rig = Rig::new(None, 300, || true);
        rig.feed(2_500, 0.0);
        rig.feed(1_000, USER);
        assert!(rig.heard().is_none());
    }

    #[test]
    fn another_voice_does_not_count_and_the_user_does() {
        let mut rig = Rig::new(Some(VoiceGate::new(Arc::new(Loud))), 5_000, || true);
        rig.feed(200, 0.0);
        rig.feed(1_500, VIDEO);
        assert!(rig.heard().is_none(), "the video is not the user");
        rig.feed(600, 0.0);
        rig.feed(1_500, USER);
        assert!(rig.heard().is_some(), "the user is");
    }

    #[test]
    fn it_reports_once_and_then_stops() {
        let looks = Arc::new(Mutex::new(0));
        let mut rig = Rig::new(None, 5_000, {
            let looks = Arc::clone(&looks);
            move || {
                *looks.lock().unwrap() += 1;
                true
            }
        });
        rig.feed(1_000, USER);
        assert!(rig.heard().is_some());
        let after_report = *looks.lock().unwrap();
        rig.feed(1_000, 0.0);
        rig.feed(1_000, USER);
        assert!(rig.heard().is_none(), "one report per watcher");
        assert_eq!(*looks.lock().unwrap(), after_report, "the thread has ended");
    }
}
