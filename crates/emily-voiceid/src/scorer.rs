//! Scoring speech against the enrolled profile, and building the gate the audio code uses.

use std::sync::Arc;

use emily_audio::{SpeakerScorer, VoiceGate};
use emily_core::Config;

use crate::error::VoiceIdError;
use crate::model::{VoiceModel, cosine};
use crate::profile::{VoiceProfile, profile_path};

/// Scores speech by cosine similarity to the user's voice print.
pub struct ProfileScorer {
    model: Arc<VoiceModel>,
    profile: VoiceProfile,
}

impl std::fmt::Debug for ProfileScorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileScorer")
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

impl ProfileScorer {
    /// Pair a model with a profile. Fails when the profile was made with another model or has
    /// the wrong size.
    pub fn new(model: Arc<VoiceModel>, profile: VoiceProfile) -> Result<Self, VoiceIdError> {
        profile.check_model(&model)?;
        Ok(Self { model, profile })
    }

    /// The cosine score of `samples`, with the reason when it cannot be measured.
    pub fn try_score(&self, samples: &[f32]) -> Result<f32, VoiceIdError> {
        let embedding = self.model.embed(samples)?;
        Ok(cosine(&embedding, &self.profile.embedding))
    }
}

impl SpeakerScorer for ProfileScorer {
    fn score(&self, samples: &[f32]) -> Option<f32> {
        match self.try_score(samples) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::debug!(error = %e, "could not score a voice");
                None
            }
        }
    }
}

/// The voice gate for this configuration: `Ok(None)` when "only my voice" is off or no voice is
/// enrolled; an error when a profile exists but the model is missing or does not fit it.
pub fn load_gate(cfg: &Config) -> Result<Option<VoiceGate>, VoiceIdError> {
    if !cfg.audio.only_my_voice {
        return Ok(None);
    }
    let Some(profile) = VoiceProfile::load(&profile_path()?)? else {
        return Ok(None);
    };
    let model = Arc::new(VoiceModel::load_default()?);
    let scorer = ProfileScorer::new(model, profile)?;
    Ok(Some(VoiceGate::new(Arc::new(scorer))))
}
