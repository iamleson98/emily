//! Always-on, fully local "Hey Emily" wake-word detection.
//!
//! * [`WakeListener`] subscribes to the shared [`emily_audio::MicHub`] (it never opens the
//!   microphone itself) and runs a streaming sherpa-onnx keyword spotter (a 3.3 M-parameter
//!   zipformer, ~17 MB int8 model) on a thread. Detections arrive as [`WakeEvent`]s on a tokio
//!   channel, labelled [`WakeLabel::Wake`] ("hey emily") or [`WakeLabel::Stop`] ("emily stop"),
//!   and carry the time the phrase ended so a capture can start from the hub's ring buffer
//!   without losing the speech that follows. Audio never leaves the process.
//! * [`calibrate`] decodes a few recordings of the user saying the wake phrase and returns extra
//!   keyword lines that match how the model hears *their* voice.
//! * [`models`] downloads and locates the KWS model (`kws-en`).
//! * [`keyword_lines`] turns a phrase into the pre-tokenized keyword lines sherpa needs,
//!   including alternative spellings/segmentations ("jarvis", "hi emily", ...), and
//!   [`Tuning::from_sensitivity`] maps `wake_sensitivity` onto the spotter's boost and
//!   threshold.
//! * [`Detector`] is the file-friendly core that the live path shares; feed it WAV samples to
//!   test or tune detection without a microphone.
//!
//! All `unsafe` is confined to the [`ffi`] module (a safe RAII wrapper over the C API).

#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod calibrate;
mod detector;
mod error;
mod ffi;
mod gate;
mod keywords;
mod listener;
pub mod models;
#[cfg(test)]
mod testutil;
mod tokens;

pub use calibrate::{MAX_CALIBRATED_LINES, calibrate, transcribe};
pub use detector::{CHUNK_SAMPLES, Detection, Detector, REFRACTORY, WakeLabel};
pub use error::WakeError;
pub use keywords::{
    BARE_STOP, MAX_LINES, Tuning, extra_keyword_lines, keyword_lines, label_for, name_variants,
    stop_keyword_lines, stop_label_for, stop_phrases,
};
pub use listener::{WakeEvent, WakeListener, WakeOptions};
pub use tokens::{TokenTable, WORD_START};

/// Sample rate the detector consumes (mono `f32`).
pub const SAMPLE_RATE: u32 = 16_000;
