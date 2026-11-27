//! Text-to-speech for Javis: local Kokoro-82M (sherpa-onnx), macOS `say`, and OpenAI.
//!
//! All synthesis is blocking; call from `spawn_blocking`. Backends are `Send + Sync` and may be
//! shared freely; the Kokoro engine serialises calls internally.

#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod error;
mod kokoro;
mod lang;
mod mix;
pub mod models;
mod openai;
mod routed;
mod system;
mod vieneu;

use std::path::Path;

use javis_core::config::TtsConfig;

pub use error::TtsError;
pub use kokoro::KokoroTts;
pub use lang::detect_language;
pub use openai::OpenAiTts;
pub use routed::RoutedTts;
pub use system::SystemTts;
pub use vieneu::{VieneuSidecar, VieneuTts};

/// Synthesised audio: mono f32 samples in -1..1.
#[derive(Debug, Clone, PartialEq)]
pub struct Speech {
    /// Mono samples.
    pub samples: Vec<f32>,
    /// Sample rate in Hz (backend dependent: 24 kHz Kokoro/OpenAI, 22.05 kHz `say`).
    pub sample_rate: u32,
}

/// Blocking; call from `spawn_blocking`. `Send + Sync`.
pub trait TextToSpeech: Send + Sync {
    /// Synthesise `text`. Empty or whitespace-only text yields empty samples.
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError>;

    /// Prepare for the first [`synthesize`](Self::synthesize) call (list voices, create cheap
    /// backends) so it does not pay for it. Best effort and never fails; the default does
    /// nothing.
    fn warm(&self) {}

    /// Block up to `timeout` until slow-starting backends (the VieNeu sidecar) can speak, and
    /// report whether they can. For tools such as `javis say` and `javis doctor`; the speaking
    /// path never calls it. The default is immediately ready.
    fn await_ready(&self, _timeout: std::time::Duration) -> bool {
        true
    }
}

/// Does `voice` look like a Kokoro voice id (`af_heart`)? Used to ignore the default Kokoro voice
/// when another backend is selected.
fn looks_like_kokoro_voice(voice: &str) -> bool {
    let b = voice.as_bytes();
    b.len() > 3 && b[2] == b'_' && b[..2].iter().all(u8::is_ascii_lowercase)
}

/// Build the speech engine for `cfg`: a [`RoutedTts`] that speaks Vietnamese, Japanese and
/// Chinese with the voices in `cfg.voices` and everything else with `cfg.backend`/`cfg.voice`.
///
/// The Kokoro model directory is resolved under `models_dir` and the OpenAI key via
/// `javis_core::secrets::resolve("openai", None)`. If the default backend is Kokoro its files are
/// verified and loaded now (a missing model says to run `javis models download <id>`); other
/// backends are created on first use. For the `system` and `openai` default backends a
/// Kokoro-style voice (such as the default `af_heart`) is ignored in favour of the engine's
/// default (`say`'s system voice / OpenAI `alloy`).
pub fn from_config(cfg: &TtsConfig, models_dir: &Path) -> Result<Box<dyn TextToSpeech>, TtsError> {
    Ok(Box::new(RoutedTts::new(cfg, models_dir)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use javis_core::config::TtsBackend;

    #[test]
    fn kokoro_voice_detection() {
        assert!(looks_like_kokoro_voice("af_heart"));
        assert!(looks_like_kokoro_voice("bm_george"));
        assert!(!looks_like_kokoro_voice("Samantha"));
        assert!(!looks_like_kokoro_voice("alloy"));
        assert!(!looks_like_kokoro_voice("en_"));
    }

    #[test]
    fn missing_kokoro_model_says_how_to_fix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = TtsConfig {
            kokoro_model: "kokoro-multi-lang".into(),
            ..TtsConfig::default()
        };
        let err = from_config(&cfg, dir.path()).err().expect("must fail");
        assert!(matches!(err, TtsError::ModelMissing { .. }));
        assert!(
            err.to_string()
                .contains("javis models download kokoro-multi-lang"),
            "{err}"
        );
    }

    #[test]
    fn default_config_without_model_fails_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = from_config(&TtsConfig::default(), dir.path())
            .err()
            .expect("must fail");
        assert!(err.to_string().contains("javis models download"), "{err}");
    }

    #[test]
    fn unknown_model_id_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = TtsConfig {
            kokoro_model: "no-such".into(),
            ..TtsConfig::default()
        };
        assert!(matches!(
            from_config(&cfg, dir.path()).err(),
            Some(TtsError::UnknownModel(_))
        ));
    }

    #[test]
    fn system_backend_builds_without_models() {
        let cfg = TtsConfig {
            backend: TtsBackend::System,
            ..TtsConfig::default()
        };
        let tts = from_config(&cfg, Path::new("/nonexistent")).expect("system backend");
        assert!(tts.synthesize("").expect("empty").samples.is_empty());
    }

    #[test]
    fn backends_are_send_sync() {
        fn assert<T: Send + Sync>() {}
        assert::<KokoroTts>();
        assert::<SystemTts>();
        assert::<OpenAiTts>();
        assert::<RoutedTts>();
        assert::<VieneuTts>();
        assert::<Box<dyn TextToSpeech>>();
    }
}
