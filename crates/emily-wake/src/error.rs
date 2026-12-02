//! Error type for the wake-word detector.

use std::path::PathBuf;

use emily_audio::AudioError;

/// Everything that can go wrong in `emily-wake`.
#[derive(Debug, thiserror::Error)]
pub enum WakeError {
    /// Required keyword-spotter model files are absent.
    #[error(
        "wake-word model files missing in {} ({missing}); run `emily models download {id}`",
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
    /// The wake phrase cannot be expressed with the model's vocabulary.
    #[error(
        "cannot use wake phrase `{0}`: it contains characters the wake-word model cannot spell"
    )]
    BadPhrase(String),
    /// The keyword spotter could not be created or failed while running.
    #[error("keyword spotter error: {0}")]
    Spotter(String),
    /// Microphone or resampler failure (includes permission and missing-device errors).
    #[error(transparent)]
    Audio(#[from] AudioError),
    /// A filesystem operation failed.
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
    /// A model archive was malformed or the download is the wrong size.
    #[error("model bundle error: {0}")]
    Bundle(String),
    /// A worker thread could not be started or died unexpectedly.
    #[error("wake-word thread error: {0}")]
    Thread(String),
}

impl WakeError {
    /// Is this a denied-microphone error (including macOS's silent all-zero stream, reported as
    /// [`AudioError::PermissionDenied`])? Callers show a permission hint instead of retrying
    /// quickly.
    pub fn is_permission(&self) -> bool {
        matches!(self, Self::Audio(AudioError::PermissionDenied))
    }

    /// Is the audio system not answering (see [`AudioError::is_unresponsive`])?
    pub fn is_unresponsive(&self) -> bool {
        matches!(self, Self::Audio(e) if e.is_unresponsive())
    }

    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io {
            path: Some(path),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_errors_are_recognised() {
        assert!(WakeError::Audio(AudioError::PermissionDenied).is_permission());
        assert!(!WakeError::Audio(AudioError::NoInputDevice).is_permission());
        assert!(!WakeError::Thread("x".into()).is_permission());
        assert!(!WakeError::BadPhrase("x".into()).is_permission());
    }
}
