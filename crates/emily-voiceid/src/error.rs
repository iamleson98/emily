//! Error type for speaker verification.

use std::path::{Path, PathBuf};

/// Everything that can go wrong in `emily-voiceid`.
#[derive(Debug, thiserror::Error)]
pub enum VoiceIdError {
    /// The voice model file is not installed (or has the wrong size).
    #[error("the voice model is not installed at {}", path.display())]
    ModelMissing {
        /// Where it should be.
        path: PathBuf,
    },
    /// The voice model could not be loaded or run.
    #[error("voice model error: {0}")]
    Model(String),
    /// There is too little audio to measure a voice.
    #[error("not enough audio to measure a voice ({got_ms} ms, need at least {need_ms} ms)")]
    TooShort {
        /// Length given.
        got_ms: u32,
        /// Least length accepted.
        need_ms: u32,
    },
    /// The voice profile is unusable (wrong model, wrong size, bad file).
    #[error("voice profile problem: {0}")]
    Profile(String),
    /// Not enough clips to build a profile.
    #[error("need at least {need} clips to build a voice profile, got {got}")]
    NotEnoughClips {
        /// Clips given.
        got: usize,
        /// Clips needed.
        need: usize,
    },
    /// A filesystem operation failed.
    #[error("I/O error{}: {source}", path.as_ref().map(|p| format!(" on {}", p.display())).unwrap_or_default())]
    Io {
        /// Path involved, if any.
        path: Option<PathBuf>,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A download request failed.
    #[error("download error: {0}")]
    Http(String),
    /// The downloaded file has the wrong size or checksum.
    #[error("downloaded file is wrong: {0}")]
    Bundle(String),
    /// A data folder could not be found.
    #[error(transparent)]
    Core(#[from] emily_core::CoreError),
}

impl VoiceIdError {
    /// A closure that wraps an I/O error with its path.
    pub(crate) fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Self + '_ {
        move |source| Self::Io {
            path: Some(path.to_path_buf()),
            source,
        }
    }
}
