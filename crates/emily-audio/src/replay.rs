//! Offline replay of VAD endpointing in simulated time.
//!
//! The live capture ([`crate::Capture`]) feeds 16 ms frames of microphone audio through a voice
//! activity classifier and an [`Endpointer`]; when enough non-speech follows speech it fires
//! [`EndpointEvent::SpeechEnded`] and the recording stops. This module runs the *same* frame
//! classification and state machine over a recorded WAV, **without sleeping**: frames are fed as
//! fast as the CPU allows and "time" is just the frame index times 16 ms. That makes it cheap to
//! ask "if the user had spoken this sentence live, when would end-of-speech have fired?" for a
//! whole test set, and to compare `end_silence_ms` / `hangover_ms` settings on real recordings.
//!
//! # Time model
//!
//! * Frame `i` covers `[i * 16 ms, (i + 1) * 16 ms)` and is *delivered* at its end, so an event
//!   triggered by frame `i` fires at `(i + 1) * 16 ms` from the start of the audio.
//! * Audio that ends mid-frame is zero-padded to a whole frame.
//! * A live recording keeps running after the last word, so once the audio is exhausted the
//!   replay keeps feeding digital silence for up to [`ReplayOptions::tail`], stopping as soon as
//!   end-of-speech fires. Recordings that were already trimmed to the speech (as `emily`
//!   saves them) therefore still produce a result; the tail is simulated, not measured.
//!
//! # Reading the result
//!
//! [`EndpointReplay::delay_after_last_speech_ms`] is the delay a user would feel: how long after
//! they stopped talking (per the classifier, before smoothing) the assistant decided they were
//! done. With default settings it is `end_silence_ms + hangover_ms`, rounded to frames. A
//! **negative** delay, or [`EndpointReplay::cut_off`], means end-of-speech fired *before* the
//! last speech: the speaker paused longer than `end_silence_ms` mid-sentence and would have been
//! cut off. Tuning end-of-turn timing is a trade-off between those two numbers.
//!
//! ```no_run
//! use emily_audio::{ReplayOptions, read_wav_16k_mono, replay_endpointing};
//!
//! # fn main() -> Result<(), emily_audio::AudioError> {
//! let samples = read_wav_16k_mono(std::path::Path::new("clip.wav"))?;
//! let result = replay_endpointing(&samples, &ReplayOptions::default());
//! println!("delay: {:?} ms, cut off: {}", result.delay_after_last_speech_ms(), result.cut_off);
//! # Ok(())
//! # }
//! ```

use std::time::Duration;

use crate::STT_SAMPLE_RATE;
use crate::vad::{
    EarshotClassifier, EndpointConfig, EndpointEvent, Endpointer, FRAME_SAMPLES, SpeechClassifier,
};

/// Settings for [`replay_endpointing`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayOptions {
    /// The endpointing parameters to simulate. Build it from the app config with
    /// `EndpointConfig { end_silence_ms, min_speech_ms, ..EndpointConfig::default() }`, which is
    /// what the live capture does.
    pub endpoint: EndpointConfig,
    /// How much digital silence may be appended after the audio while waiting for
    /// end-of-speech. Must exceed `end_silence_ms + hangover_ms` for trimmed audio to fire.
    pub tail: Duration,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            endpoint: EndpointConfig::default(),
            tail: Duration::from_secs(5),
        }
    }
}

/// What the endpointer would have done with a recording. All times are measured from the start
/// of the audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointReplay {
    /// Length of the audio itself (not counting the simulated tail).
    pub audio_len: Duration,
    /// When [`EndpointEvent::SpeechStarted`] fired; `None` if the VAD never heard enough speech.
    pub speech_started_at: Option<Duration>,
    /// When [`EndpointEvent::SpeechEnded`] fired; `None` if it never did (no speech, or the tail
    /// was too short). May be later than `audio_len`: the simulated tail supplied the silence.
    pub speech_ended_at: Option<Duration>,
    /// End of the last frame the classifier called speech (before hangover smoothing), looking
    /// at the whole recording; `None` if there was none.
    pub last_speech_end: Option<Duration>,
    /// End-of-speech fired and the classifier heard more speech afterwards: the speaker paused
    /// longer than the end-silence setting and the live recording would have stopped early.
    pub cut_off: bool,
}

impl EndpointReplay {
    /// Milliseconds from the end of the audio to the end-of-speech event. Positive: it fired
    /// after the audio ended (the usual case for audio trimmed to the speech); negative: it
    /// fired inside the audio. `None` if it never fired.
    pub fn delay_after_audio_end_ms(&self) -> Option<i64> {
        self.speech_ended_at
            .map(|at| signed_ms(at) - signed_ms(self.audio_len))
    }

    /// Milliseconds from the end of the last speech frame to the end-of-speech event: the wait
    /// the speaker experiences. Negative when the event fired before the last speech (see
    /// [`EndpointReplay::cut_off`]). `None` if it never fired or there was no speech.
    pub fn delay_after_last_speech_ms(&self) -> Option<i64> {
        Some(signed_ms(self.speech_ended_at?) - signed_ms(self.last_speech_end?))
    }
}

fn signed_ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// Duration of `frames` VAD frames.
fn frames_to_duration(frames: usize) -> Duration {
    let samples = (frames * FRAME_SAMPLES) as u64;
    Duration::from_micros(samples * 1_000_000 / u64::from(STT_SAMPLE_RATE))
}

/// Replay `samples` (mono, 16 kHz) through the production VAD (earshot) and endpointer.
/// See the [module documentation](self) for the time model.
pub fn replay_endpointing(samples: &[f32], opts: &ReplayOptions) -> EndpointReplay {
    replay_with(samples, opts, EarshotClassifier::new())
}

/// [`replay_endpointing`] with an arbitrary classifier (tests use an energy threshold so the
/// synthetic audio does not have to fool a neural VAD).
pub(crate) fn replay_with<C: SpeechClassifier>(
    samples: &[f32],
    opts: &ReplayOptions,
    mut classifier: C,
) -> EndpointReplay {
    let mut endpointer = Endpointer::new(opts.endpoint);
    let audio_frames = samples.len().div_ceil(FRAME_SAMPLES);
    let tail_frames = (opts.tail.as_secs_f64() * f64::from(STT_SAMPLE_RATE) / FRAME_SAMPLES as f64)
        .ceil() as usize;

    let mut started = None;
    let mut ended: Option<usize> = None; // index of the frame that fired the end
    let mut last_speech_frame: Option<usize> = None;
    let mut speech_after_end = false;
    let mut frame_buf = [0.0f32; FRAME_SAMPLES];

    for i in 0..audio_frames + tail_frames {
        if i >= audio_frames && ended.is_some() {
            break; // nothing left to learn from the simulated silence
        }
        let raw = if i < audio_frames {
            let start = i * FRAME_SAMPLES;
            let chunk = &samples[start..(start + FRAME_SAMPLES).min(samples.len())];
            frame_buf.fill(0.0);
            frame_buf[..chunk.len()].copy_from_slice(chunk);
            classifier.is_speech(&frame_buf)
        } else {
            false // simulated silence is non-speech by construction; skip the classifier
        };
        if raw {
            last_speech_frame = Some(i);
            if ended.is_some() {
                speech_after_end = true;
            }
        }
        match endpointer.push(raw).1 {
            Some(EndpointEvent::SpeechStarted) => started = Some(i),
            Some(EndpointEvent::SpeechEnded) => ended = Some(i),
            None => {}
        }
    }

    EndpointReplay {
        audio_len: Duration::from_micros(
            samples.len() as u64 * 1_000_000 / u64::from(STT_SAMPLE_RATE),
        ),
        speech_started_at: started.map(|i| frames_to_duration(i + 1)),
        speech_ended_at: ended.map(|i| frames_to_duration(i + 1)),
        last_speech_end: last_speech_frame.map(|i| frames_to_duration(i + 1)),
        cut_off: speech_after_end,
    }
}

/// Incremental endpointing for live audio that must be kept whole: feed it chunks of any size
/// (mono, 16 kHz) as they arrive and ask whether end-of-speech has fired.
///
/// [`crate::Capture`] returns audio trimmed to the speech; a caller that wants the untrimmed
/// recording (natural pauses, real trailing silence) collects the samples itself, for example
/// from a [`crate::MicSubscription`], and uses this to decide when to stop. It runs the same
/// VAD and [`Endpointer`] as [`replay_endpointing`].
pub struct StreamingEndpointer {
    classifier: Box<dyn SpeechClassifier + Send>,
    endpointer: Endpointer,
    pending: Vec<f32>,
    ended: bool,
    heard_raw_speech: bool,
    silence_frames: u32,
}

impl StreamingEndpointer {
    /// An endpointer using the production VAD.
    pub fn new(cfg: EndpointConfig) -> Self {
        Self::with_classifier(cfg, Box::new(EarshotClassifier::new()))
    }

    pub(crate) fn with_classifier(
        cfg: EndpointConfig,
        classifier: Box<dyn SpeechClassifier + Send>,
    ) -> Self {
        Self {
            classifier,
            endpointer: Endpointer::new(cfg),
            pending: Vec::new(),
            ended: false,
            heard_raw_speech: false,
            silence_frames: 0,
        }
    }

    /// Feed more audio. Returns `true` once end-of-speech has fired (and from then on).
    pub fn push(&mut self, samples: &[f32]) -> bool {
        self.pending.extend_from_slice(samples);
        let whole = self.pending.len() / FRAME_SAMPLES * FRAME_SAMPLES;
        for n in 0..whole / FRAME_SAMPLES {
            let frame = &self.pending[n * FRAME_SAMPLES..(n + 1) * FRAME_SAMPLES];
            let raw = self.classifier.is_speech(frame);
            if raw {
                self.heard_raw_speech = true;
                self.silence_frames = 0;
            } else if self.heard_raw_speech {
                self.silence_frames += 1;
            }
            if self.endpointer.push(raw).1 == Some(EndpointEvent::SpeechEnded) {
                self.ended = true;
            }
        }
        self.pending.drain(..whole);
        self.ended
    }

    /// Has speech started?
    pub fn has_speech(&self) -> bool {
        self.endpointer.has_speech()
    }

    /// Has end-of-speech fired?
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Milliseconds of speech detected so far.
    pub fn speech_ms(&self) -> u32 {
        self.endpointer.speech_ms()
    }

    /// Milliseconds since the last frame the classifier called speech; 0 before any speech.
    pub fn trailing_silence_ms(&self) -> u32 {
        self.silence_frames * (FRAME_SAMPLES as u32 * 1000 / STT_SAMPLE_RATE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Energy-threshold classifier for synthetic audio.
    struct Energy;
    impl SpeechClassifier for Energy {
        fn is_speech(&mut self, frame: &[f32]) -> bool {
            (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt() > 0.1
        }
    }

    fn tone(ms: usize) -> Vec<f32> {
        (0..ms * 16).map(|i| (i as f32 * 0.3).sin() * 0.5).collect()
    }

    fn silence(ms: usize) -> Vec<f32> {
        vec![0.0; ms * 16]
    }

    fn replay(audio: &[f32], opts: &ReplayOptions) -> EndpointReplay {
        replay_with(audio, opts, Energy)
    }

    fn cat(parts: &[Vec<f32>]) -> Vec<f32> {
        parts.concat()
    }

    #[test]
    fn fires_end_silence_plus_hangover_after_the_last_speech() {
        let audio = cat(&[silence(500), tone(1000), silence(2000)]);
        let r = replay(&audio, &ReplayOptions::default());
        // Defaults: 800 ms end silence + 150 ms hangover (rounded up to whole 16 ms frames).
        let delay = r.delay_after_last_speech_ms().unwrap();
        assert!((900..=1000).contains(&delay), "delay {delay}");
        assert!(!r.cut_off);
        let started = r.speech_started_at.unwrap();
        assert!(started >= Duration::from_millis(500) && started < Duration::from_millis(700));
        let last = r.last_speech_end.unwrap();
        assert!(last >= Duration::from_millis(1480) && last <= Duration::from_millis(1520));
    }

    #[test]
    fn trimmed_audio_fires_in_the_simulated_tail() {
        // Exactly what `emily eval record` saves: speech with ~200 ms of padding, no real silence.
        let audio = cat(&[silence(200), tone(1000), silence(200)]);
        let r = replay(&audio, &ReplayOptions::default());
        let after_audio = r.delay_after_audio_end_ms().unwrap();
        assert!(
            after_audio > 0,
            "fires after the audio ended: {after_audio}"
        );
        let after_speech = r.delay_after_last_speech_ms().unwrap();
        assert!(after_speech > after_audio);
        assert_eq!(r.audio_len, Duration::from_millis(1400));
    }

    #[test]
    fn a_tail_that_is_too_short_never_fires() {
        let audio = cat(&[tone(1000), silence(100)]);
        let opts = ReplayOptions {
            tail: Duration::from_millis(300),
            ..ReplayOptions::default()
        };
        let r = replay(&audio, &opts);
        assert!(r.speech_started_at.is_some());
        assert_eq!(r.speech_ended_at, None);
        assert_eq!(r.delay_after_last_speech_ms(), None);
        assert!(!r.cut_off);
    }

    #[test]
    fn a_long_pause_mid_sentence_cuts_the_speaker_off() {
        let audio = cat(&[tone(800), silence(1500), tone(800), silence(2000)]);
        let r = replay(&audio, &ReplayOptions::default());
        assert!(r.cut_off);
        assert!(r.delay_after_last_speech_ms().unwrap() < 0);
        assert!(r.speech_ended_at.unwrap() < Duration::from_millis(3100));
    }

    #[test]
    fn a_short_pause_is_bridged() {
        let audio = cat(&[tone(800), silence(400), tone(800), silence(2000)]);
        let r = replay(&audio, &ReplayOptions::default());
        assert!(!r.cut_off);
        assert!(r.delay_after_last_speech_ms().unwrap() > 0);
    }

    #[test]
    fn a_longer_end_silence_means_a_longer_delay_and_survives_the_pause() {
        let audio = cat(&[tone(800), silence(1500), tone(800), silence(3000)]);
        let patient = ReplayOptions {
            endpoint: EndpointConfig {
                end_silence_ms: 1800,
                ..EndpointConfig::default()
            },
            tail: Duration::from_secs(5),
        };
        let r = replay(&audio, &patient);
        assert!(!r.cut_off, "a 1.8 s window rides out a 1.5 s pause");
        let delay = r.delay_after_last_speech_ms().unwrap();
        assert!((1900..=2000).contains(&delay), "delay {delay}");
    }

    #[test]
    fn silence_and_empty_audio_produce_no_events() {
        for audio in [silence(3000), Vec::new()] {
            let r = replay(&audio, &ReplayOptions::default());
            assert_eq!(r.speech_started_at, None);
            assert_eq!(r.speech_ended_at, None);
            assert_eq!(r.last_speech_end, None);
            assert_eq!(r.delay_after_audio_end_ms(), None);
            assert!(!r.cut_off);
        }
    }

    #[test]
    fn a_blip_shorter_than_min_speech_is_ignored() {
        let audio = cat(&[silence(500), tone(32), silence(3000)]);
        let opts = ReplayOptions {
            endpoint: EndpointConfig {
                hangover_ms: 0, // the hangover would stretch a 2-frame blip past min_speech
                ..EndpointConfig::default()
            },
            ..ReplayOptions::default()
        };
        let r = replay(&audio, &opts);
        assert_eq!(r.speech_started_at, None);
        assert_eq!(r.speech_ended_at, None);
    }

    #[test]
    fn a_partial_final_frame_is_padded_not_dropped() {
        // 100 samples of loud audio is less than one frame.
        let audio: Vec<f32> = (0..100).map(|_| 0.9).collect();
        let r = replay(&audio, &ReplayOptions::default());
        assert_eq!(r.last_speech_end, Some(frames_to_duration(1)));
    }

    #[test]
    fn streaming_matches_the_replay_whatever_the_chunk_size() {
        let audio = cat(&[silence(300), tone(900), silence(2000)]);
        for chunk in [1, 320, 700, 4096] {
            let mut s =
                StreamingEndpointer::with_classifier(EndpointConfig::default(), Box::new(Energy));
            let mut fired_at = None;
            let mut fed = 0;
            for block in audio.chunks(chunk) {
                fed += block.len();
                if s.push(block) && fired_at.is_none() {
                    fired_at = Some(fed);
                }
            }
            assert!(s.ended() && s.has_speech(), "chunk {chunk}");
            let at_ms = fired_at.unwrap() / 16;
            // 300 + 900 ms of audio, then 800 ms silence + 150 ms hangover (frame-rounded),
            // noticed at the end of the chunk that completed it.
            assert!(
                (2100..=2300 + chunk / 16).contains(&at_ms),
                "chunk {chunk}: {at_ms}"
            );
            assert!(s.speech_ms() >= 900);
        }
    }

    #[test]
    fn streaming_reports_trailing_silence_since_the_last_speech() {
        let mut s =
            StreamingEndpointer::with_classifier(EndpointConfig::default(), Box::new(Energy));
        assert_eq!(s.trailing_silence_ms(), 0);
        s.push(&silence(1000));
        assert_eq!(s.trailing_silence_ms(), 0, "no speech yet");
        s.push(&tone(500));
        s.push(&silence(640));
        let t = s.trailing_silence_ms();
        assert!((624..=656).contains(&t), "{t}");
        assert!(!s.ended());
    }

    /// Real speech from the macOS synthesiser through the production VAD. Skipped where `say`
    /// is not available (this is a fixture generated at test time, not stored in the repo).
    #[test]
    fn synthesized_speech_through_the_real_vad() {
        let dir = std::env::temp_dir().join(format!("emily-replay-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("say.wav");
        // A named voice: the system default may be a Siri voice, which `say -o` cannot render.
        let made = std::process::Command::new("say")
            .args(["-v", "Samantha"])
            .arg("-o")
            .arg(&wav)
            .arg("--data-format=LEI16@16000")
            .arg("What is the weather like today")
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            eprintln!("skipped: `say` is not available");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let samples = crate::read_wav_16k_mono(&wav).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let r = replay_endpointing(&samples, &ReplayOptions::default());
        assert!(r.speech_started_at.is_some(), "{r:?}");
        assert!(!r.cut_off, "{r:?}");
        let delay = r.delay_after_last_speech_ms().expect("fired");
        assert!((800..=1300).contains(&delay), "delay {delay} ms, {r:?}");
    }
}
