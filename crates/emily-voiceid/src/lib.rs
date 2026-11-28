//! "Only my voice": speaker verification for Emily.
//!
//! * [`VoiceModel`] runs a small speaker-embedding model (3D-Speaker CAM++, 29.6 MB, via
//!   sherpa-onnx) and turns speech into a unit-length voice print.
//! * [`VoiceProfile`] is the user's averaged voice print, built from a few clips with
//!   [`build_profile`] and stored privately at [`profile_path`].
//! * [`ProfileScorer`] implements [`emily_audio::SpeakerScorer`]; [`load_gate`] builds the
//!   [`emily_audio::VoiceGate`] the audio code uses.
//! * [`models`] knows where the model file lives and downloads it (size and checksum checked).
//!
//! Audio and voice prints never leave the machine, and a voice print is never logged.

#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod error;
mod model;
pub mod models;
mod profile;
mod scorer;

pub use error::VoiceIdError;
pub use model::{MIN_EMBED_MS, SAMPLE_RATE, VoiceModel, cosine};
pub use profile::{
    MIN_CLIPS, OUTLIER_BELOW, PROFILE_VERSION, VoiceProfile, build_profile, outliers,
    profile_modified, profile_path,
};
pub use scorer::{ProfileScorer, load_gate};
