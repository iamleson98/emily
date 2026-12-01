//! Pronunciation scoring: how an attempt at a known Japanese target sounded.
//!
//! The model is `wav2vec2-large-xlsr-japanese-hiragana` (Apache-2.0), exported to int8 ONNX
//! (about 320 MB; `tools/pronounce-ja/export.py`), in `<models>/ja-scorer/`. It runs on the ONNX
//! Runtime Emily already has ([`ort`]), loads on first use (about a second) and unloads after
//! five idle minutes. The scoring itself is in [`ctc`].

pub mod ctc;
#[cfg(not(windows))]
mod ort;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use emily_core::LazyModel;

pub use ctc::{Check, Fault};

/// The folder of the model under the models directory.
pub const DIR: &str = "ja-scorer";
/// The model file in [`DIR`].
pub const MODEL_FILE: &str = "model.int8.onnx";
/// The vocabulary file in [`DIR`].
pub const VOCAB_FILE: &str = "vocab.json";
/// The blank token of the model.
const BLANK: &str = "[PAD]";
/// Unload after this long unused.
const IDLE: Duration = Duration::from_secs(300);
/// Threads for one attempt (an attempt takes well under 100 ms).
#[cfg(not(windows))]
const THREADS: i32 = 4;
/// Shortest audio worth scoring (0.2 s at 16 kHz).
const MIN_SAMPLES: usize = 3_200;

/// Something that can check an attempt at a target (the real model, or a fake in tests).
pub trait Checker: Send + Sync {
    /// Check `audio` (16 kHz mono) as an attempt at `kana`. `None` = no scorer or no usable
    /// audio.
    fn check(&self, audio: &[f32], kana: &str) -> Option<Check>;
    /// Start loading the model in the background.
    fn prewarm(&self) {}
    /// Whether this checker can score at all (the model is installed).
    fn available(&self) -> bool;
}

/// The loaded model.
struct Model {
    #[cfg(not(windows))]
    session: ort::Session,
    vocab: usize,
    blank: usize,
    kana: Vec<(char, usize)>,
}

impl Model {
    fn load(dir: &Path) -> Result<Self> {
        let vocab_text = std::fs::read_to_string(dir.join(VOCAB_FILE))
            .with_context(|| format!("reading {}", dir.join(VOCAB_FILE).display()))?;
        let vocab: std::collections::HashMap<String, usize> =
            serde_json::from_str(&vocab_text).context("bad vocab.json")?;
        let blank = *vocab.get(BLANK).context("vocab.json has no [PAD]")?;
        let size = vocab.values().max().map_or(0, |m| m + 1);
        let mut kana: Vec<(char, usize)> = vocab
            .iter()
            .filter_map(|(token, &id)| {
                let mut chars = token.chars();
                let c = chars.next()?;
                (chars.next().is_none() && (('ぁ'..='ゖ').contains(&c) || c == 'ー'))
                    .then_some((c, id))
            })
            .collect();
        kana.sort_unstable();
        #[cfg(not(windows))]
        {
            let started = std::time::Instant::now();
            let session =
                ort::Session::load(&dir.join(MODEL_FILE), THREADS, "input_values", "logits")?;
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Japanese scorer loaded"
            );
            Ok(Self {
                session,
                vocab: size,
                blank,
                kana,
            })
        }
        #[cfg(windows)]
        {
            // TODO(windows): sherpa-onnx links ONNX Runtime dynamically there; load it from the
            // DLL instead.
            let _ = (size, blank, kana);
            anyhow::bail!("pronunciation scoring is not built for Windows yet")
        }
    }

    #[cfg(not(windows))]
    fn logprobs(&self, audio: &[f32]) -> Result<ctc::LogProbs> {
        let mut x = normalise(audio);
        let (shape, logits) = self.session.run(&mut x)?;
        let vocab = shape.last().copied().unwrap_or(0);
        let vocab = usize::try_from(vocab).context("bad output shape")?;
        anyhow::ensure!(
            vocab == self.vocab,
            "the model has {vocab} outputs, vocab.json {}",
            self.vocab
        );
        Ok(ctc::LogProbs::from_logits(
            &logits, vocab, self.blank, &self.kana,
        ))
    }

    #[cfg(windows)]
    fn logprobs(&self, _audio: &[f32]) -> Result<ctc::LogProbs> {
        anyhow::bail!("pronunciation scoring is not built for Windows yet")
    }
}

/// Zero mean, unit variance (the model's preprocessing).
fn normalise(audio: &[f32]) -> Vec<f32> {
    let n = audio.len().max(1) as f64;
    let mean = audio.iter().map(|&x| f64::from(x)).sum::<f64>() / n;
    let var = audio
        .iter()
        .map(|&x| (f64::from(x) - mean).powi(2))
        .sum::<f64>()
        / n;
    let scale = 1.0 / (var.sqrt() + 1e-7);
    audio
        .iter()
        .map(|&x| ((f64::from(x) - mean) * scale) as f32)
        .collect()
}

/// The real scorer: the model in `<models>/ja-scorer`, loaded lazily.
pub struct Scorer {
    dir: PathBuf,
    model: Arc<LazyModel<Model, anyhow::Error>>,
}

impl Scorer {
    /// The scorer for the models directory `models_dir` (nothing is loaded yet).
    pub fn new(models_dir: &Path) -> Self {
        let dir = models_dir.join(DIR);
        let load_dir = dir.clone();
        Self {
            dir,
            model: Arc::new(LazyModel::new("ja-scorer", IDLE, move || {
                Model::load(&load_dir)
            })),
        }
    }
}

impl Checker for Scorer {
    fn check(&self, audio: &[f32], kana: &str) -> Option<Check> {
        if !self.available() || audio.len() < MIN_SAMPLES {
            return None;
        }
        let target = ctc::to_hiragana(kana);
        if target.is_empty() {
            return None;
        }
        let model = match self.model.get() {
            Ok(model) => model,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "the Japanese scorer did not load");
                return None;
            }
        };
        let started = std::time::Instant::now();
        let lp = match model.logprobs(audio) {
            Ok(lp) => lp,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "scoring failed");
                return None;
            }
        };
        let result = ctc::check(&lp, &target);
        tracing::info!(
            target = kana,
            heard = %result.heard,
            worst = result.moras.iter().map(|m| m.0).fold(0.0, f64::max),
            ms = started.elapsed().as_millis() as u64,
            "attempt scored"
        );
        Some(result)
    }

    fn prewarm(&self) {
        if self.available() {
            self.model.prewarm();
        }
    }

    fn available(&self) -> bool {
        !cfg!(windows) && self.dir.join(MODEL_FILE).is_file() && self.dir.join(VOCAB_FILE).is_file()
    }
}

/// A checker for tests: says the learner said whatever [`fake::Fake::say`] set last.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::Mutex;

    use super::{Check, Checker, ctc};

    /// The fake checker.
    #[derive(Default)]
    pub struct Fake {
        /// `None` = not installed.
        pub said: Mutex<Option<String>>,
    }

    impl Fake {
        /// Installed, and the next attempts sound like `kana`.
        pub fn saying(kana: &str) -> Self {
            Self {
                said: Mutex::new(Some(kana.to_owned())),
            }
        }

        /// The next attempts sound like `kana`.
        pub fn say(&self, kana: &str) {
            *self.said.lock().unwrap() = Some(kana.to_owned());
        }
    }

    impl Checker for Fake {
        fn check(&self, _audio: &[f32], kana: &str) -> Option<Check> {
            let said = self.said.lock().unwrap().clone()?;
            Some(ctc::check(
                &ctc::tests::speaking(&said),
                &ctc::to_hiragana(kana),
            ))
        }
        fn available(&self) -> bool {
            self.said.lock().unwrap().is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_is_normalised() {
        let x = normalise(&[1.0, 3.0, 1.0, 3.0]);
        assert!(
            (x[0] + 1.0).abs() < 1e-4 && (x[1] - 1.0).abs() < 1e-4,
            "{x:?}"
        );
    }

    #[test]
    fn without_the_model_nothing_is_scored() {
        let dir = tempfile::tempdir().unwrap();
        let scorer = Scorer::new(dir.path());
        assert!(!scorer.available());
        assert_eq!(scorer.check(&[0.1; 16_000], "あ"), None);
    }

    /// Needs the model in `~/Library/Application Support/emily/models/ja-scorer` and a WAV of
    /// a Japanese word: `JA_SCORER_WAV=path JA_SCORER_KANA=かな cargo test -p emily-japanese
    /// --release -- --ignored real_model --nocapture`. Never point it at private recordings in
    /// committed code.
    #[test]
    #[ignore = "needs the scoring model and a WAV"]
    fn real_model_scores_a_wav() {
        let home = std::env::var("HOME").unwrap();
        let models = Path::new(&home).join("Library/Application Support/emily/models");
        let wav = std::env::var("JA_SCORER_WAV").unwrap();
        let kana = std::env::var("JA_SCORER_KANA").unwrap();
        let audio = read_wav_16k(Path::new(&wav));
        let scorer = Scorer::new(&models);
        assert!(scorer.available());
        let result = scorer.check(&audio, &kana).unwrap();
        println!("{kana}: heard {} moras {:?}", result.heard, result.moras);
    }

    /// The Phase 0 bench on synthetic voices, through the Rust scorer: how many deliberate
    /// mistakes are caught and how many right takes raise a false alarm, per margin. Run with
    /// `JA_BENCH_AUDIO=~/Library/Caches/emily-phase0/kyoko cargo test -p emily-japanese
    /// --release -- --ignored bench_on_the_test_set --nocapture`. Synthetic audio only.
    #[test]
    #[ignore = "needs the scoring model and the Phase 0 synthetic audio"]
    fn bench_on_the_test_set() {
        let home = std::env::var("HOME").unwrap();
        let models = Path::new(&home).join("Library/Application Support/emily/models");
        let audio = PathBuf::from(std::env::var("JA_BENCH_AUDIO").unwrap());
        let set = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/pronounce-ja/testset.psv"),
        )
        .unwrap();
        let rows: Vec<Vec<&str>> = set
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.split('|').collect())
            .collect();
        let kana_of = |id: &str| rows.iter().find(|r| r[0] == id).map(|r| r[5]).unwrap();
        let scorer = Scorer::new(&models);
        assert!(scorer.available());
        let mut oks = Vec::new();
        let mut errs = Vec::new();
        let started = std::time::Instant::now();
        for row in &rows {
            let (id, kind, reference, err) = (row[0], row[1], row[2], row[3]);
            let path = audio.join(format!("{id}.wav"));
            if !path.exists() || err == "accent" {
                continue;
            }
            let target = if kind == "err" {
                kana_of(reference)
            } else {
                row[5]
            };
            let result = scorer.check(&read_wav_16k(&path), target).unwrap();
            let worst = result.moras.iter().map(|m| m.0).fold(0.0, f64::max);
            if kind == "ok" {
                if let Some((mora, fault)) = result.worst(5.0) {
                    println!(
                        "  false alarm {id} {target} mora {mora}: {fault:?} ({worst:.1}) heard {}",
                        result.heard
                    );
                }
                oks.push((id, worst));
            } else {
                errs.push((id, worst, result.worst(5.0).map(|(_, f)| f.clone())));
            }
        }
        println!(
            "{} right takes, {} mistakes, {:?}",
            oks.len(),
            errs.len(),
            started.elapsed()
        );
        for margin in [3.0, 5.0, 7.0] {
            let caught = errs.iter().filter(|e| e.1 > margin).count();
            let alarms = oks.iter().filter(|o| o.1 > margin).count();
            println!(
                "margin {margin}: caught {caught}/{} false alarms {alarms}/{}",
                errs.len(),
                oks.len()
            );
        }
        for (id, worst, fault) in &errs {
            println!("  {id} {worst:.1} {fault:?}");
        }
    }

    /// 16-bit or float mono 16 kHz WAV, the plain way (test helper).
    fn read_wav_16k(path: &Path) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap();
        let mut i = 12;
        let (mut format, mut bits) = (1u16, 16u16);
        while i + 8 <= bytes.len() {
            let id = &bytes[i..i + 4];
            let len = u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap()) as usize;
            let body = &bytes[i + 8..(i + 8 + len).min(bytes.len())];
            if id == b"fmt " {
                format = u16::from_le_bytes([body[0], body[1]]);
                bits = u16::from_le_bytes([body[14], body[15]]);
                assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()), 16_000);
            } else if id == b"data" {
                return match (format, bits) {
                    (3, 32) => body
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect(),
                    _ => body
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
                        .collect(),
                };
            }
            i += 8 + len + (len & 1);
        }
        panic!("no data chunk");
    }
}
