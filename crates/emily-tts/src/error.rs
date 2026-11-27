//! Error type for text-to-speech.

use std::path::PathBuf;

/// Everything that can go wrong in `emily-tts`.
#[derive(Debug, thiserror::Error)]
pub enum TtsError {
    /// Required model files are absent.
    #[error(
        "Kokoro model files missing in {} ({missing}); run `emily models download {id}`",
        dir.display()
    )]
    ModelMissing {
        /// Directory that was checked.
        dir: PathBuf,
        /// Comma-separated list of missing entries.
        missing: String,
        /// Catalog id to download.
        id: String,
    },
    /// The configured Kokoro model id is neither in the catalog nor an absolute directory.
    #[error("unknown Kokoro model `{0}`; see `emily models list`")]
    UnknownModel(String),
    /// The model does not have the requested voice (and no close substitute).
    #[error("voice `{voice}` is not available in this model; available: {available}")]
    UnknownVoice {
        /// Requested voice.
        voice: String,
        /// Comma-separated voices of the loaded model.
        available: String,
    },
    /// The synthesis engine failed.
    #[error("speech synthesis failed: {0}")]
    Synthesis(String),
    /// A filesystem or process operation failed.
    #[error("I/O error{}: {source}", path.as_ref().map(|p| format!(" on {}", p.display())).unwrap_or_default())]
    Io {
        /// Path involved, if any.
        path: Option<PathBuf>,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// An HTTP request failed.
    #[error("HTTP error: {0}")]
    Http(String),
    /// Audio could not be decoded.
    #[error("audio decoding failed: {0}")]
    Audio(String),
    /// A model archive was malformed or the download is the wrong size.
    #[error("model bundle error: {0}")]
    Bundle(String),
    /// A backend failed to set up recently and is not retried until the pause ends.
    #[error("backend unavailable (will retry later): {0}")]
    Unavailable(String),
    /// Missing configuration such as an API key.
    #[error(transparent)]
    Config(#[from] emily_core::CoreError),
}

impl TtsError {
    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io {
            path: Some(path),
            source,
        }
    }
}
