//! The detection core shared by the live microphone path and the file-based path.
//!
//! A [`Detector`] consumes 16 kHz mono `f32` audio in any chunking (the live path uses
//! [`CHUNK_SAMPLES`], 100 ms), resets the spotter stream after every hit, and ignores further
//! hits for [`REFRACTORY`] of audio.

use std::path::Path;
use std::time::Duration;

use crate::error::WakeError;
use crate::ffi::{SAMPLE_RATE, Spotter};
use crate::keywords::{
    Tuning, extra_keyword_lines, keyword_lines, label_for, stop_keyword_lines, stop_label_for,
};
use crate::models::locate;
use crate::tokens::TokenTable;

/// Samples per chunk fed to the spotter by the live path (100 ms at 16 kHz).
pub const CHUNK_SAMPLES: usize = 1_600;
/// After a detection the stream is reset and further detections are ignored for this long.
pub const REFRACTORY: Duration = Duration::from_millis(1_500);
/// Silence prepended by [`Detector::scan`]: a live stream never starts mid-word, and the model
/// needs a little context before speech to behave as it does on a microphone.
const LEAD_SECS: f32 = 0.5;
/// Silence appended by [`Detector::scan`] so a phrase at the very end of a clip can complete
/// (the decoder needs trailing blank frames after the last piece).
const FLUSH_SECS: f32 = 0.6;

/// Which keyword group matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WakeLabel {
    /// The wake phrase (`hey javis`), or one of the user's extra keywords.
    Wake,
    /// A stop phrase (`javis stop`, `stop javis`, `hey javis stop`): "be quiet", not "listen".
    Stop,
}

/// A detected wake phrase.
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    /// The configured phrase (as passed to [`Detector::new`]), for both labels.
    pub phrase: String,
    /// Wake phrase or stop phrase.
    pub label: WakeLabel,
    /// Stream position, in seconds of audio fed since construction or the last
    /// [`Detector::reset`], at which the match fired (end of the chunk that completed it).
    pub at_secs: f32,
    /// Estimated stream position of the *end of the phrase* (in the same clock as `at_secs`):
    /// where the model emitted the keyword's last piece. Always `<= at_secs`; equal to it when
    /// the model reported no timing. Audio after this point is what the user said next.
    pub end_secs: f32,
}

/// Wake-word detector over a continuous audio stream.
pub struct Detector {
    spotter: Spotter,
    phrase: String,
    wake_label: String,
    stop_label: String,
    samples_fed: u64,
    refractory_left: usize,
}

impl Detector {
    /// Load the model from `model_dir` and compile keyword lines for `phrase` at `sensitivity`
    /// (see [`Tuning::from_sensitivity`]), plus the stop phrases ([`crate::stop_phrases`]).
    pub fn new(model_dir: &Path, phrase: &str, sensitivity: f32) -> Result<Self, WakeError> {
        Self::with_extra(model_dir, phrase, sensitivity, &[])
    }

    /// Like [`Detector::new`] with `extra` keywords appended as wake lines (see
    /// [`crate::extra_keyword_lines`] for the accepted forms; [`crate::calibrate`] produces
    /// them).
    pub fn with_extra(
        model_dir: &Path,
        phrase: &str,
        sensitivity: f32,
        extra: &[String],
    ) -> Result<Self, WakeError> {
        let files = locate(model_dir)?;
        let table = TokenTable::load(&files.tokens)?;
        let mut lines = keyword_lines(phrase, &table, sensitivity);
        if lines.is_empty() {
            return Err(WakeError::BadPhrase(phrase.to_owned()));
        }
        let extra = extra_keyword_lines(extra, phrase, &table, sensitivity, &lines);
        lines.extend(extra);
        lines.extend(stop_keyword_lines(phrase, &table, sensitivity));
        Self::from_lines(
            model_dir,
            phrase,
            &lines,
            Tuning::from_sensitivity(sensitivity),
        )
    }

    /// Like [`Detector::new`] but with explicit keyword lines (already tokenized, with
    /// `@label` equal to [`label_for`]`(phrase)` for wake lines and [`stop_label_for`] for stop
    /// lines) and tuning. For experiments and tuning tools.
    pub fn from_lines(
        model_dir: &Path,
        phrase: &str,
        lines: &[String],
        tuning: Tuning,
    ) -> Result<Self, WakeError> {
        let files = locate(model_dir)?;
        tracing::debug!(?lines, "wake keyword lines");
        let spotter = Spotter::new(&files, &(lines.join("\n") + "\n"), tuning)?;
        Ok(Self {
            spotter,
            phrase: phrase.trim().to_owned(),
            wake_label: label_for(phrase),
            stop_label: stop_label_for(phrase),
            samples_fed: 0,
            refractory_left: 0,
        })
    }

    /// Feed audio; returns a detection if a keyword completed in this audio and the detector is
    /// not in its refractory period. At most one detection is returned per call, so keep calls
    /// shorter than [`REFRACTORY`] (the live path feeds [`CHUNK_SAMPLES`]).
    pub fn accept(&mut self, samples: &[f32]) -> Option<Detection> {
        let in_refractory = self.refractory_left > 0;
        self.refractory_left = self.refractory_left.saturating_sub(samples.len());
        self.samples_fed += samples.len() as u64;
        // The spotter resets its own stream on a hit, so a hit during the refractory period is
        // simply dropped here.
        let hit = self.spotter.process(samples)?;
        if in_refractory {
            return None;
        }
        let label = if hit.label == self.stop_label {
            WakeLabel::Stop
        } else {
            if hit.label != self.wake_label {
                tracing::warn!(keyword = %hit.label, expected = %self.wake_label, "unexpected keyword label");
            }
            WakeLabel::Wake
        };
        self.refractory_left = (REFRACTORY.as_secs_f64() * f64::from(SAMPLE_RATE)) as usize;
        let at_secs = self.samples_fed as f32 / SAMPLE_RATE as f32;
        let ago = hit.ended_secs_ago.unwrap_or(0.0) as f32;
        Some(Detection {
            phrase: self.phrase.clone(),
            label,
            at_secs,
            end_secs: (at_secs - ago).max(0.0),
        })
    }

    /// Reset the stream (drop buffered audio and decoder state) and end any refractory period.
    /// Used when detection resumes after a pause so stale audio cannot complete a phrase.
    pub fn reset(&mut self) {
        self.spotter.reset();
        self.refractory_left = 0;
        self.samples_fed = 0;
    }

    /// Run a whole clip (16 kHz mono) through the detector in [`CHUNK_SAMPLES`] chunks, exactly
    /// as the live path does, embedded in [`LEAD_SECS`] of silence before and [`FLUSH_SECS`]
    /// after. Returns every detection; [`Detection::at_secs`] counts from the start of the
    /// leading silence.
    pub fn scan(&mut self, samples: &[f32]) -> Vec<Detection> {
        let silence = [0.0f32; CHUNK_SAMPLES];
        let chunks_of = |secs: f32| (secs * SAMPLE_RATE as f32) as usize / CHUNK_SAMPLES;
        let mut found = Vec::new();
        for _ in 0..chunks_of(LEAD_SECS) {
            found.extend(self.accept(&silence));
        }
        for chunk in samples.chunks(CHUNK_SAMPLES) {
            found.extend(self.accept(chunk));
        }
        for _ in 0..chunks_of(FLUSH_SECS) {
            found.extend(self.accept(&silence));
        }
        found
    }
}
