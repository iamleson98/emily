//! The speaker-embedding model: audio in, a unit-length "voice print" out.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use sherpa_rs::speaker_id::{EmbeddingExtractor, ExtractorConfig};

use crate::error::VoiceIdError;
use crate::models;

/// Sample rate the model expects.
pub const SAMPLE_RATE: u32 = 16_000;
/// Least audio that is embedded (shorter clips give noise).
pub const MIN_EMBED_MS: u32 = 300;

/// A loaded speaker-embedding model. Safe to share between threads: the model runs one clip at a
/// time.
pub struct VoiceModel {
    extractor: Mutex<EmbeddingExtractor>,
    dim: usize,
}

impl std::fmt::Debug for VoiceModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceModel")
            .field("dim", &self.dim)
            .finish_non_exhaustive()
    }
}

impl VoiceModel {
    /// Load the model from the default models folder. Fails with
    /// [`VoiceIdError::ModelMissing`] when it is not installed (or is the wrong size).
    pub fn load_default() -> Result<Self, VoiceIdError> {
        let path = models::model_path()?;
        if !models::has_right_size(&path) {
            return Err(VoiceIdError::ModelMissing { path });
        }
        Self::load(&path)
    }

    /// Load a model file. Uses one CPU thread: a clip takes tens of milliseconds.
    pub fn load(path: &Path) -> Result<Self, VoiceIdError> {
        if !std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Err(VoiceIdError::ModelMissing {
                path: path.to_path_buf(),
            });
        }
        let extractor = EmbeddingExtractor::new(ExtractorConfig {
            model: path.to_string_lossy().into_owned(),
            provider: Some("cpu".into()),
            num_threads: Some(1),
            debug: false,
        })
        .map_err(|e| VoiceIdError::Model(format!("could not load {}: {e}", path.display())))?;
        let dim = extractor.embedding_size;
        if dim == 0 {
            return Err(VoiceIdError::Model("the model reports no output".into()));
        }
        Ok(Self {
            extractor: Mutex::new(extractor),
            dim,
        })
    }

    /// Length of the vectors [`embed`](Self::embed) returns.
    pub fn dim(&self) -> usize {
        self.dim
    }

    fn lock(&self) -> MutexGuard<'_, EmbeddingExtractor> {
        self.extractor.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The voice print of `samples_16k` (mono, 16 kHz, mostly speech), L2-normalised. Never
    /// panics: bad input and model failures are errors.
    pub fn embed(&self, samples_16k: &[f32]) -> Result<Vec<f32>, VoiceIdError> {
        let got_ms = (samples_16k.len() as u64 * 1000 / u64::from(SAMPLE_RATE)) as u32;
        if got_ms < MIN_EMBED_MS {
            return Err(VoiceIdError::TooShort {
                got_ms,
                need_ms: MIN_EMBED_MS,
            });
        }
        if samples_16k.iter().any(|s| !s.is_finite()) {
            return Err(VoiceIdError::Model("audio has invalid samples".into()));
        }
        let raw = self
            .lock()
            .compute_speaker_embedding(samples_16k.to_vec(), SAMPLE_RATE)
            .map_err(|e| VoiceIdError::Model(e.to_string()))?;
        if raw.len() != self.dim {
            return Err(VoiceIdError::Model(format!(
                "the model returned {} numbers, expected {}",
                raw.len(),
                self.dim
            )));
        }
        normalised(raw)
            .ok_or_else(|| VoiceIdError::Model("the model returned no voice print".into()))
    }
}

/// `v / |v|`; `None` for a zero or non-finite vector.
pub(crate) fn normalised(mut v: Vec<f32>) -> Option<Vec<f32>> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if !norm.is_finite() || norm < 1e-9 {
        return None;
    }
    for x in &mut v {
        *x /= norm;
    }
    Some(v)
}

/// Cosine similarity of two vectors (0 when either is empty or zero, or the lengths differ).
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom < 1e-12 { 0.0 } else { dot / denom }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalising_and_cosine() {
        let v = normalised(vec![3.0, 4.0]).expect("norm");
        assert!((v[0] - 0.6).abs() < 1e-6 && (v[1] - 0.8).abs() < 1e-6);
        assert!(normalised(vec![0.0, 0.0]).is_none());
        assert!(normalised(vec![f32::NAN, 1.0]).is_none());
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    #[test]
    fn a_missing_model_is_a_typed_error_not_a_panic() {
        let err = VoiceModel::load(Path::new("/nonexistent/model.onnx")).expect_err("missing");
        assert!(matches!(err, VoiceIdError::ModelMissing { .. }));
    }
}
