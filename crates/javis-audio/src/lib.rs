//! Audio I/O for Javis: microphone capture with VAD endpointing, an ordered playback queue,
//! synthesized earcons, device selection and WAV helpers.
//!
//! The microphone is shared through a [`MicHub`]: one input stream, a ~2 s ring buffer for
//! pre-roll, any number of subscribers ([`MicSubscription`]), opened on demand and closed when
//! unused. [`Capture::start_from_hub`] records from it without opening a device.
//!
//! Everything downstream of capture works with mono `f32` samples at [`STT_SAMPLE_RATE`].
//! Objects that are `!Send` (the cpal input stream, rodio's output sink) live on dedicated
//! threads; the public handles ([`Capture`], [`Player`]) are `Send + Sync` and talk to those
//! threads over channels.

#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod capture;
mod cues;
mod devices;
mod error;
mod hub;
mod player;
mod probe;
mod replay;
mod resample;
mod source;
mod vad;
mod wav;

pub use capture::{Capture, CaptureEvent, CaptureOptions, Utterance};
pub use cues::{Cue, synthesize_cue};
pub use devices::{list_input_devices, list_output_devices};
pub use error::AudioError;
pub use hub::{CHUNK_SAMPLES as MIC_CHUNK_SAMPLES, MicChunk, MicFeeder, MicHub, MicSubscription};
pub use player::Player;
pub use replay::{EndpointReplay, ReplayOptions, StreamingEndpointer, replay_endpointing};
pub use resample::{StreamResampler, resample_mono};
pub use vad::{EndpointConfig, EndpointEvent, Endpointer, trim_to_speech};
pub use wav::{read_wav_16k_mono, write_wav};

/// Sample rate everything downstream of capture uses.
pub const STT_SAMPLE_RATE: u32 = 16_000;
