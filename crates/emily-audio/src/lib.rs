//! Audio I/O for Emily: microphone capture with VAD endpointing, an ordered playback queue,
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

mod barge;
mod capture;
mod cues;
mod devices;
mod echo;
mod error;
mod hub;
mod player;
mod probe;
mod replay;
mod resample;
mod resume;
mod source;
mod vad;
mod voice;
#[cfg(target_os = "macos")]
mod vpio;
#[cfg(windows)]
mod wasapi_aec;
mod wasapi_glue;
mod wav;

pub use barge::{
    BARGE_IN_SPEECH_MS, BARGE_IN_WARMUP, BargeIn, BargeInWatcher, HEADSET_FLOOR, HEADSET_SPEECH_MS,
};
pub use capture::{Capture, CaptureEvent, CaptureOptions, Utterance};
pub use cues::{Cue, synthesize_cue};
pub use devices::{default_output_name, list_input_devices, list_output_devices};
pub use echo::EchoLink;
pub use error::AudioError;
pub use hub::{CHUNK_SAMPLES as MIC_CHUNK_SAMPLES, MicChunk, MicFeeder, MicHub, MicSubscription};
pub use player::Player;
pub use replay::{EndpointReplay, ReplayOptions, StreamingEndpointer, replay_endpointing};
pub use resample::{StreamResampler, resample_mono};
pub use resume::{ResumeWatcher, SpeechStart};
pub use vad::{EndpointConfig, EndpointEvent, Endpointer, trim_to_speech};
pub use voice::{ACCEPT_AT, MIN_SCORED_MS, REJECT_BELOW, SpeakerScorer, Verdict, VoiceGate};
pub use wav::{read_wav_16k_mono, write_wav};

/// Sample rate everything downstream of capture uses.
pub const STT_SAMPLE_RATE: u32 = 16_000;
