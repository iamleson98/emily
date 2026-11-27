//! Semantic embeddings behind a trait, plus a deterministic test embedder.
//!
//! The store never depends on a particular model: it holds an optional
//! `Arc<dyn Embedder>` that can be set or removed at runtime. Vectors are stored L2-normalized,
//! keyed by content hash and [`Embedder::model_id`], so switching models invalidates them.

use crate::error::MemoryError;

/// Expected embedding width for the planned MiniLM-class English model.
pub const DEFAULT_DIM: usize = 384;

/// Whether a text is a search query or a stored passage (some models prefix them differently).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedKind {
    /// A search query.
    Query,
    /// A memory being indexed.
    Passage,
}

/// Turns text into dense vectors. Implementations must be cheap to call from any thread.
pub trait Embedder: Send + Sync {
    /// Vector width.
    fn dim(&self) -> usize;
    /// Embed `texts`; returns one vector per input, in order. Output need not be normalized.
    fn embed(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>, MemoryError>;
    /// Stable identifier of the model (stored with every vector; a change invalidates them).
    fn model_id(&self) -> &str;
    /// Cosine similarity below which a semantic hit is ignored (model dependent).
    fn min_similarity(&self) -> f32 {
        0.30
    }
    /// Cosine similarity at or above which two memories count as near-duplicates.
    fn duplicate_similarity(&self) -> f32 {
        0.90
    }
}

/// L2-normalize in place (zero vectors stay zero).
pub fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v {
            *x /= norm;
        }
    }
}

/// Dot product (the cosine of two normalized vectors).
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// A deterministic embedder for tests and the eval: hashed character 3-grams and word
/// unigrams of the lowercased text, signed-bucketed into `dim` slots. It captures spelling
/// overlap ("reply"/"replies"), not meaning; the real model is what adds paraphrase recall.
#[derive(Debug, Clone)]
pub struct HashedNgramEmbedder {
    dim: usize,
}

impl HashedNgramEmbedder {
    /// A test embedder of width `dim` (use [`DEFAULT_DIM`] to mimic the real model).
    pub fn new(dim: usize) -> Self {
        Self { dim: dim.max(8) }
    }

    fn fnv(s: &str, seed: u64) -> u64 {
        let mut h = 0xcbf29ce484222325u64 ^ seed;
        for b in s.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }

    fn add(&self, v: &mut [f32], feature: &str, weight: f32) {
        let h = Self::fnv(feature, 0);
        let idx = (h % self.dim as u64) as usize;
        let sign = if Self::fnv(feature, 0x9e37) & 1 == 0 {
            1.0
        } else {
            -1.0
        };
        v[idx] += sign * weight;
    }

    fn embed_one(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0.0f32; self.dim];
        for word in crate::text::terms(text) {
            self.add(&mut v, &format!("w:{word}"), 1.5);
            let padded: Vec<char> = format!("^{word}$").chars().collect();
            for w in padded.windows(3) {
                let g: String = w.iter().collect();
                self.add(&mut v, &format!("c:{g}"), 1.0);
            }
        }
        normalize(&mut v);
        v
    }
}

impl Default for HashedNgramEmbedder {
    fn default() -> Self {
        Self::new(DEFAULT_DIM)
    }
}

impl Embedder for HashedNgramEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, texts: &[&str], _kind: EmbedKind) -> Result<Vec<Vec<f32>>, MemoryError> {
        Ok(texts.iter().map(|t| self.embed_one(t)).collect())
    }

    fn model_id(&self) -> &str {
        "test-hashed-ngram-v1"
    }

    fn min_similarity(&self) -> f32 {
        0.35
    }

    fn duplicate_similarity(&self) -> f32 {
        0.85
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_normalized_and_spelling_aware() {
        let e = HashedNgramEmbedder::default();
        let v = e
            .embed(
                &[
                    "Prefers replies in English",
                    "Prefers English reply",
                    "Owns a red bicycle",
                ],
                EmbedKind::Passage,
            )
            .unwrap();
        assert_eq!(v[0].len(), 384);
        assert!((dot(&v[0], &v[0]) - 1.0).abs() < 1e-4);
        assert!(dot(&v[0], &v[1]) > dot(&v[0], &v[2]) + 0.3);
        let again = e.embed(&["Owns a red bicycle"], EmbedKind::Query).unwrap();
        assert_eq!(again[0], v[2]);
    }
}
