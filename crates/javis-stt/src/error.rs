//! Error type for speech-to-text.

use std::path::PathBuf;

/// Everything that can go wrong in `javis-stt`.
#[derive(Debug, thiserror::Error)]
pub enum SttError {
    /// The model file does not exist.
    #[error(
        "speech model not found at {}; run `javis models download <id>` (see `javis models list`)",
        .0.display()
    )]
    ModelMissing(PathBuf),
    /// whisper.cpp could not load the model.
    #[error("failed to load whisper model {}: {message}", path.display())]
    Load {
        /// The model file.
        path: PathBuf,
        /// Underlying message.
        message: String,
    },
    /// Inference failed.
    #[error("transcription failed: {0}")]
    Transcribe(String),
    /// The caller cancelled the transcription via `TranscribeOptions::cancel`.
    #[error("transcription cancelled")]
    Cancelled,
    /// A filesystem operation failed.
    #[error("I/O error on {}: {source}", path.display())]
    Io {
        /// The path involved.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// An HTTP request failed.
    #[error("download failed: {0}")]
    Http(String),
    /// The downloaded file had the wrong size.
    #[error("downloaded file has {actual} bytes, expected {expected}")]
    SizeMismatch {
        /// Size the catalog promises.
        expected: u64,
        /// Size on disk.
        actual: u64,
    },
}
