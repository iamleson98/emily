//! Error type for the audio crate.

/// Errors produced by `javis-audio`.
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    /// The OS refused microphone access.
    #[error(
        "microphone permission denied: allow access in System Settings → Privacy & Security → \
         Microphone, then try again"
    )]
    PermissionDenied,
    /// No usable input (microphone) device exists.
    #[error(
        "no input device available: connect a microphone or check System Settings → Sound → Input"
    )]
    NoInputDevice,
    /// No usable output (speaker) device exists.
    #[error("no output device available: check System Settings → Sound → Output")]
    NoOutputDevice,
    /// A device or stream operation failed.
    #[error("audio device error: {0}")]
    Device(String),
    /// Resampling failed.
    #[error("resampling error: {0}")]
    Resample(String),
    /// A WAV file could not be read or written.
    #[error("WAV error: {0}")]
    Wav(#[from] hound::Error),
    /// The audio worker thread could not be started or died unexpectedly.
    #[error("audio thread error: {0}")]
    Thread(String),
}

impl AudioError {
    /// Map a cpal error to the most specific variant.
    pub(crate) fn from_cpal(err: &cpal::Error, input: bool) -> Self {
        match err.kind() {
            cpal::ErrorKind::PermissionDenied => Self::PermissionDenied,
            cpal::ErrorKind::DeviceNotAvailable if input => Self::NoInputDevice,
            cpal::ErrorKind::DeviceNotAvailable => Self::NoOutputDevice,
            _ => Self::Device(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_message_mentions_settings() {
        let msg = AudioError::PermissionDenied.to_string();
        assert!(msg.contains("Microphone"));
        assert!(msg.contains("permission denied"));
    }

    #[test]
    fn cpal_permission_maps() {
        let e = cpal::Error::new(cpal::ErrorKind::PermissionDenied);
        assert!(matches!(
            AudioError::from_cpal(&e, true),
            AudioError::PermissionDenied
        ));
        let e = cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable);
        assert!(matches!(
            AudioError::from_cpal(&e, true),
            AudioError::NoInputDevice
        ));
        assert!(matches!(
            AudioError::from_cpal(&e, false),
            AudioError::NoOutputDevice
        ));
    }
}
