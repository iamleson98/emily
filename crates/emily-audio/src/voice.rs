//! "Only my voice": telling the enrolled user's voice apart from other voices (a video, the TV,
//! other people) so they neither interrupt Emily nor end up in what she transcribes.
//!
//! This crate does not know how voices are compared. A [`SpeakerScorer`] (implemented by
//! `emily-voiceid` with a speaker-embedding model) scores a stretch of speech against the
//! user's voice profile, and a [`VoiceGate`] turns that score into a [`Verdict`]. Everything
//! fails open: no scorer, a too-short clip or a model error all give [`Verdict::Unsure`], which
//! callers treat exactly like today's behaviour (the speech counts).

use std::fmt;
use std::sync::Arc;

/// Speech shorter than this is not scored (the score would be noise).
pub const MIN_SCORED_MS: u32 = 700;
/// A whole recording with less speech than this is never rejected by its final score: a
/// one-syllable answer (a drill's "kya") scores anywhere from 0.1 to 0.8 for the same speaker,
/// so a low score on it says nothing. Live windows (barge-in, cutting a video out mid-speech)
/// are not affected.
pub const MIN_REJECT_MS: u32 = 1400;
/// Scores at or above this are the user.
pub const ACCEPT_AT: f32 = 0.40;
/// Scores below this are clearly someone else. Between the two the gate is unsure and the
/// speech counts.
pub const REJECT_BELOW: f32 = 0.25;

/// Scores speech against the enrolled user's voice.
pub trait SpeakerScorer: Send + Sync {
    /// Cosine similarity (about -1..1, higher = more alike) between `samples` (16 kHz mono,
    /// mostly speech) and the user's voice profile; `None` when it cannot tell (model error).
    /// May take tens of milliseconds: never call it on a realtime audio thread.
    fn score(&self, samples: &[f32]) -> Option<f32>;
}

/// Is this speech the user's?
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verdict {
    /// The user's voice.
    Mine(f32),
    /// Clearly someone else's voice.
    NotMine(f32),
    /// Cannot tell (too short, between the thresholds, or no score): counts as the user's.
    Unsure(Option<f32>),
}

impl Verdict {
    /// Only [`Verdict::NotMine`] rejects speech.
    pub fn is_not_mine(self) -> bool {
        matches!(self, Verdict::NotMine(_))
    }

    /// The score behind the verdict, for logging.
    pub fn score(self) -> Option<f32> {
        match self {
            Verdict::Mine(s) | Verdict::NotMine(s) => Some(s),
            Verdict::Unsure(s) => s,
        }
    }
}

/// A scorer plus the thresholds that turn its scores into verdicts. Cheap to clone.
#[derive(Clone)]
pub struct VoiceGate {
    scorer: Arc<dyn SpeakerScorer>,
    accept_at: f32,
    reject_below: f32,
}

impl fmt::Debug for VoiceGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VoiceGate")
            .field("accept_at", &self.accept_at)
            .field("reject_below", &self.reject_below)
            .finish_non_exhaustive()
    }
}

impl VoiceGate {
    /// A gate with the default thresholds.
    pub fn new(scorer: Arc<dyn SpeakerScorer>) -> Self {
        Self::with_thresholds(scorer, ACCEPT_AT, REJECT_BELOW)
    }

    /// A gate with explicit thresholds (`reject_below <= accept_at`).
    pub fn with_thresholds(
        scorer: Arc<dyn SpeakerScorer>,
        accept_at: f32,
        reject_below: f32,
    ) -> Self {
        Self {
            scorer,
            accept_at,
            reject_below: reject_below.min(accept_at),
        }
    }

    /// Judge `samples` (16 kHz mono) holding `speech_ms` of detected speech.
    pub fn judge(&self, samples: &[f32], speech_ms: u32) -> Verdict {
        if speech_ms < MIN_SCORED_MS {
            return Verdict::Unsure(None);
        }
        match self.scorer.score(samples) {
            Some(s) if s >= self.accept_at => Verdict::Mine(s),
            Some(s) if s < self.reject_below => Verdict::NotMine(s),
            other => Verdict::Unsure(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Option<f32>);
    impl SpeakerScorer for Fixed {
        fn score(&self, _: &[f32]) -> Option<f32> {
            self.0
        }
    }

    fn gate(score: Option<f32>) -> VoiceGate {
        VoiceGate::new(Arc::new(Fixed(score)))
    }

    #[test]
    fn scores_become_verdicts() {
        assert_eq!(gate(Some(0.7)).judge(&[], 2000), Verdict::Mine(0.7));
        assert_eq!(gate(Some(0.1)).judge(&[], 2000), Verdict::NotMine(0.1));
        assert_eq!(gate(Some(0.3)).judge(&[], 2000), Verdict::Unsure(Some(0.3)));
        assert_eq!(gate(None).judge(&[], 2000), Verdict::Unsure(None));
    }

    #[test]
    fn short_speech_is_never_rejected() {
        assert_eq!(
            gate(Some(0.0)).judge(&[], MIN_SCORED_MS - 1),
            Verdict::Unsure(None)
        );
        assert!(gate(Some(0.0)).judge(&[], MIN_SCORED_MS).is_not_mine());
    }
}
