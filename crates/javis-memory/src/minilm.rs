//! `sentence-transformers/all-MiniLM-L6-v2` as an [`Embedder`]: a 6-layer BERT run with candle
//! on the CPU, mean pooling over the attention mask, L2 normalization, at most 256 tokens.
//!
//! The model files are data (safetensors + JSON), never code. The inference code is behind the
//! `embeddings` cargo feature; the catalog constants and [`load_embedder`] always exist so the
//! app can list and download the model, and `load_embedder` simply returns `None` when the
//! feature is off.

use std::path::Path;
use std::sync::Arc;

use crate::embed::Embedder;
use crate::error::MemoryError;

/// Catalog id and folder name under the models directory.
pub const MODEL_ID: &str = "all-MiniLM-L6-v2";
/// One-line description for `javis models list`.
pub const DESCRIPTION: &str = "English sentence embeddings for semantic memory search (all-MiniLM-L6-v2, 384-d, from huggingface.co/sentence-transformers/all-MiniLM-L6-v2).";
/// Where the files come from (`{BASE_URL}/{file}`).
pub const BASE_URL: &str =
    "https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/resolve/main";
/// Files to download: `(name, exact size in bytes)`.
pub const FILES: &[(&str, u64)] = &[
    ("model.safetensors", 90_868_376),
    ("tokenizer.json", 466_247),
    ("config.json", 612),
];
/// Total download size in bytes.
pub fn total_size() -> u64 {
    FILES.iter().map(|(_, n)| n).sum()
}

/// Files of the model missing (or of the wrong size) in `dir` (the model's own folder).
pub fn missing_files(dir: &Path) -> Vec<&'static str> {
    FILES
        .iter()
        .filter(|(name, size)| std::fs::metadata(dir.join(name)).map_or(true, |m| m.len() != *size))
        .map(|(name, _)| *name)
        .collect()
}

/// Download the model files into `<models_dir>/all-MiniLM-L6-v2`, skipping files that are
/// already complete. Each file goes to `<name>.part` and is renamed once its size matches the
/// catalog. `progress(done, total)` counts bytes over all files.
pub async fn download(
    models_dir: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<std::path::PathBuf, MemoryError> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    let dir = models_dir.join(MODEL_ID);
    let total = total_size();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| MemoryError::io(&dir, e))?;
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(60))
        .user_agent(concat!("javis/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| MemoryError::Index(format!("http client: {e}")))?;
    let mut done = 0u64;
    for (name, size) in FILES {
        let dest = dir.join(name);
        if tokio::fs::metadata(&dest)
            .await
            .is_ok_and(|m| m.len() == *size)
        {
            done += size;
            progress(done, total);
            continue;
        }
        let part = dir.join(format!("{name}.part"));
        let url = format!("{BASE_URL}/{name}");
        let resp = client
            .get(&url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| MemoryError::Index(format!("download {url}: {e}")))?;
        let mut out = tokio::fs::File::create(&part)
            .await
            .map_err(|e| MemoryError::io(&part, e))?;
        let mut got = 0u64;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| MemoryError::Index(format!("download {url}: {e}")))?;
            out.write_all(&chunk)
                .await
                .map_err(|e| MemoryError::io(&part, e))?;
            got += chunk.len() as u64;
            progress(done + got, total);
        }
        out.flush().await.map_err(|e| MemoryError::io(&part, e))?;
        drop(out);
        if got != *size {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(MemoryError::Index(format!(
                "{name}: expected {size} bytes, got {got}"
            )));
        }
        tokio::fs::rename(&part, &dest)
            .await
            .map_err(|e| MemoryError::io(&dest, e))?;
        done += size;
    }
    Ok(dir)
}

/// Load the model from `<models_dir>/all-MiniLM-L6-v2` if the feature is built in and the
/// files are present. Failures are logged and give `None` (memory then stays keyword-only).
pub fn load_embedder(models_dir: &Path) -> Option<Arc<dyn Embedder>> {
    #[cfg(feature = "embeddings")]
    {
        let dir = models_dir.join(MODEL_ID);
        if !missing_files(&dir).is_empty() {
            return None;
        }
        match imp::MiniLmEmbedder::load(&dir) {
            Ok(e) => Some(Arc::new(e)),
            Err(err) => {
                tracing::warn!("could not load {MODEL_ID}: {err}");
                None
            }
        }
    }
    #[cfg(not(feature = "embeddings"))]
    {
        let _ = models_dir;
        None
    }
}

#[cfg(feature = "embeddings")]
pub use imp::MiniLmEmbedder;

#[cfg(feature = "embeddings")]
mod imp {
    use std::collections::HashMap;
    use std::path::Path;

    use candle_core::{DType, Device, Tensor};
    use candle_nn::VarBuilder;
    use candle_transformers::models::bert::{BertModel, Config};
    use tokenizers::{PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

    use crate::embed::{EmbedKind, Embedder, normalize};
    use crate::error::MemoryError;

    /// Longest input in tokens (longer text is truncated).
    pub const MAX_TOKENS: usize = 256;
    /// Passages per forward pass.
    const BATCH: usize = 16;

    /// MiniLM-L6 sentence embedder (384-d, normalized).
    pub struct MiniLmEmbedder {
        model: BertModel,
        tokenizer: Tokenizer,
        device: Device,
        min_similarity: f32,
        duplicate_similarity: f32,
    }

    fn err(what: &str, e: impl std::fmt::Display) -> MemoryError {
        MemoryError::Index(format!("{what}: {e}"))
    }

    impl MiniLmEmbedder {
        /// Cosine floor for a semantic hit, chosen on the eval (see `tests/eval.rs`).
        pub const MIN_SIMILARITY: f32 = 0.30;
        /// Cosine at or above which two memories are the same fact.
        pub const DUPLICATE_SIMILARITY: f32 = 0.90;

        /// Load weights and tokenizer from `dir` (`model.safetensors`, `tokenizer.json`,
        /// `config.json`).
        pub fn load(dir: &Path) -> Result<Self, MemoryError> {
            let device = Device::Cpu;
            let config: Config = serde_json::from_slice(&read(&dir.join("config.json"))?)?;
            let mut tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
                .map_err(|e| err("tokenizer", e))?;
            tokenizer
                .with_truncation(Some(TruncationParams {
                    max_length: MAX_TOKENS,
                    ..TruncationParams::default()
                }))
                .map_err(|e| err("tokenizer truncation", e))?;
            tokenizer.with_padding(Some(PaddingParams {
                strategy: PaddingStrategy::BatchLongest,
                ..PaddingParams::default()
            }));
            let tensors = read_safetensors(&dir.join("model.safetensors"), &device)?;
            let vb = VarBuilder::from_tensors(tensors, DType::F32, &device);
            let model = BertModel::load(vb, &config).map_err(|e| err("model", e))?;
            Ok(Self {
                model,
                tokenizer,
                device,
                min_similarity: Self::MIN_SIMILARITY,
                duplicate_similarity: Self::DUPLICATE_SIMILARITY,
            })
        }

        /// Override the thresholds (used by the eval to sweep them).
        pub fn with_thresholds(mut self, min_similarity: f32, duplicate_similarity: f32) -> Self {
            self.min_similarity = min_similarity;
            self.duplicate_similarity = duplicate_similarity;
            self
        }

        fn forward(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, candle_core::Error> {
            let encodings = self
                .tokenizer
                .encode_batch(texts.to_vec(), true)
                .map_err(|e| candle_core::Error::Msg(e.to_string()))?;
            let n = encodings.len();
            let len = encodings.first().map_or(0, |e| e.get_ids().len());
            let flat = |f: fn(&tokenizers::Encoding) -> &[u32]| -> Vec<u32> {
                encodings
                    .iter()
                    .flat_map(|e| f(e).iter().copied())
                    .collect()
            };
            let ids = Tensor::from_vec(flat(|e| e.get_ids()), (n, len), &self.device)?;
            let types = Tensor::from_vec(flat(|e| e.get_type_ids()), (n, len), &self.device)?;
            let mask = Tensor::from_vec(flat(|e| e.get_attention_mask()), (n, len), &self.device)?;
            let hidden = self.model.forward(&ids, &types, Some(&mask))?; // (n, len, 384)
            let maskf = mask.to_dtype(DType::F32)?.unsqueeze(2)?; // (n, len, 1)
            let summed = hidden.broadcast_mul(&maskf)?.sum(1)?; // (n, 384)
            let counts = maskf.sum(1)?.clamp(1e-9, f64::MAX)?; // (n, 1)
            let pooled = summed.broadcast_div(&counts)?;
            pooled.to_vec2::<f32>()
        }
    }

    /// Read an f32 safetensors file one tensor at a time. No mmap (the workspace forbids
    /// unsafe) and no whole-file or whole-tensor staging buffer: those would transiently
    /// double the 90 MB of weights and the allocator keeps the freed copy resident.
    fn read_safetensors(
        path: &Path,
        device: &Device,
    ) -> Result<HashMap<String, Tensor>, MemoryError> {
        use std::io::{Read, Seek, SeekFrom};
        let io = |e| MemoryError::io(path, e);
        let mut file = std::fs::File::open(path).map_err(io)?;
        let mut len = [0u8; 8];
        file.read_exact(&mut len).map_err(io)?;
        let header_len = u64::from_le_bytes(len);
        if header_len > 16 * 1024 * 1024 {
            return Err(err("weights", "implausible safetensors header"));
        }
        let mut header = vec![0u8; header_len as usize];
        file.read_exact(&mut header).map_err(io)?;
        let header: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&header)?;
        let data_start = 8 + header_len;
        let mut out = HashMap::new();
        // 64 KiB staging buffer: tensors are decoded straight into their final Vec<f32>.
        let mut chunk = vec![0u8; 64 * 1024];
        for (name, info) in &header {
            if name == "__metadata__" || info["dtype"] != "F32" {
                continue; // e.g. the unused i64 position_ids
            }
            let shape: Vec<usize> = info["shape"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|d| d.as_u64().map(|d| d as usize))
                        .collect()
                })
                .unwrap_or_default();
            let (Some(begin), Some(end)) = (
                info["data_offsets"][0].as_u64(),
                info["data_offsets"][1].as_u64(),
            ) else {
                return Err(err("weights", format!("bad offsets for {name}")));
            };
            let bytes = (end - begin) as usize;
            if !bytes.is_multiple_of(4) || bytes / 4 != shape.iter().product::<usize>() {
                return Err(err("weights", format!("size mismatch for {name}")));
            }
            file.seek(SeekFrom::Start(data_start + begin)).map_err(io)?;
            let mut values: Vec<f32> = Vec::with_capacity(bytes / 4);
            let mut left = bytes;
            while left > 0 {
                let n = left.min(chunk.len());
                file.read_exact(&mut chunk[..n]).map_err(io)?;
                values.extend(
                    chunk[..n]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| f32::from_le_bytes(*b)),
                );
                left -= n;
            }
            let t = Tensor::from_vec(values, shape, device).map_err(|e| err(name, e))?;
            out.insert(name.clone(), t);
        }
        Ok(out)
    }

    fn read(path: &Path) -> Result<Vec<u8>, MemoryError> {
        std::fs::read(path).map_err(|e| MemoryError::io(path, e))
    }

    impl Embedder for MiniLmEmbedder {
        fn dim(&self) -> usize {
            crate::embed::DEFAULT_DIM
        }

        fn embed(&self, texts: &[&str], _kind: EmbedKind) -> Result<Vec<Vec<f32>>, MemoryError> {
            // Sort by length so each batch pads little, then restore the input order.
            let mut order: Vec<usize> = (0..texts.len()).collect();
            order.sort_by_key(|&i| texts[i].len());
            let mut out: Vec<Vec<f32>> = vec![Vec::new(); texts.len()];
            for chunk in order.chunks(BATCH) {
                let batch: Vec<&str> = chunk.iter().map(|&i| texts[i]).collect();
                let vecs = self.forward(&batch).map_err(|e| err("embed", e))?;
                for (&i, mut v) in chunk.iter().zip(vecs) {
                    normalize(&mut v);
                    out[i] = v;
                }
            }
            Ok(out)
        }

        fn model_id(&self) -> &str {
            super::MODEL_ID
        }

        fn min_similarity(&self) -> f32 {
            self.min_similarity
        }

        fn duplicate_similarity(&self) -> f32 {
            self.duplicate_similarity
        }
    }
}
